// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! These witnesses use real CPython, Git/rg and three independent MCP transports.
use super::*;
use crate::mcp::{ServerConfig, select_sources};

struct Rig {
    _dir: tempfile::TempDir,
    service: Service,
    manager: Manager,
    services: TaskGroup,
}
impl Rig {
    async fn start() -> Self {
        Self::start_managed(false).await
    }
    async fn start_managed(managed: bool) -> Self {
        Self::start_in(tempfile::tempdir().unwrap(), SessionId::new(), managed).await
    }
    async fn start_in(dir: tempfile::TempDir, session: SessionId, managed: bool) -> Self {
        Self::start_with_completion(dir, session, managed, None).await
    }
    async fn start_with_completion(
        dir: tempfile::TempDir,
        session: SessionId,
        managed: bool,
        completion: Option<mpsc::Sender<Wake>>,
    ) -> Self {
        let cwd = dir.path().join("source");
        tokio::fs::create_dir(&cwd).await.unwrap();
        let python = process::resolve("python3")
            .await
            .expect("fixture requires local Python 3");
        let config = |tag: &str| ServerConfig {
            command: python.to_string_lossy().into(),
            args: vec![
                "-u".into(),
                "-c".into(),
                include_str!("fixture.py").into(),
                tag.into(),
                dir.path().to_string_lossy().into(),
            ],
            env: BTreeMap::new(),
            timeout_s: 2,
            trust_hints: false,
        };
        let servers = [("a".into(), config("a")), ("z".into(), config("z"))].into();
        let launcher = if managed {
            let source = dir.path().join("implementation");
            tokio::fs::create_dir(&source).await.unwrap();
            let kb = dir.path().join("knowledge");
            tokio::fs::create_dir(&kb).await.unwrap();
            let context = json!({"guard_version":1,"seat_id":Ulid::new(),"process_generation":1,"grant_epoch":1,"provider_revision":1,
                "knowledge_binding":{"root_id":"kb","revision":1,"path":kb},
                "workspace":{"workspace_id":Ulid::new(),"revision":1,"state":"in_use"},"cwd":source,"target":{"kind":"local"}});
            tokio::fs::write(
                dir.path().join("context.json"),
                serde_json::to_vec(&context).unwrap(),
            )
            .await
            .unwrap();
            [("native".into(), config("native"))].into()
        } else {
            BTreeMap::new()
        };
        let (mut servers, _) = select_sources(servers, BTreeMap::new(), launcher);
        let endpoint = Endpoint::new().await.unwrap();
        Manager::with_python(&mut servers, &endpoint.socket());
        let mut services = TaskGroup::new(CancellationToken::new());
        let (tx, mut rx) = tokio::sync::mpsc::channel(256);
        let stop = services.cancel.clone();
        services.spawn(async move{loop{tokio::select!{biased;_=stop.cancelled()=>break,r=rx.recv()=>{if r.is_none(){break;}}}}});
        let mut manager = Manager::start_in(
            servers,
            Set::default(),
            tx,
            &mut services,
            Some(cwd.clone()),
        );
        // The fixture's launcher selection owns admission. A parent seat's
        // environment cannot turn the fixture's standalone runs into managed ones.
        manager.use_fixture_context();
        let service = Service::start(
            endpoint,
            dir.path().join("sessions"),
            session,
            cwd,
            manager.clone(),
            Set::default(),
            &mut services,
            completion,
        )
        .await
        .unwrap();
        let rig = Self {
            _dir: dir,
            service,
            manager,
            services,
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if rig
                    .manager
                    .servers()
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|s| s["ready"] == true)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        rig
    }
    async fn call(&self, name: &str, args: Value) -> Value {
        let reply = self
            .manager
            .raw_call(
                &self.manager.capture(),
                "bboxy_python",
                name,
                args,
                None,
                &self.services.cancel,
            )
            .await
            .unwrap();
        reply["structuredContent"].clone()
    }
    async fn run(&self, source: &str) -> Value {
        let start = self.call("python_execute", json!({"source":source})).await;
        self.finish(
            start["execution_id"]
                .as_str()
                .unwrap_or_else(|| panic!("python_execute did not start: {start}")),
        )
        .await
    }
    /// The settled full record (`detail`), where receipts and chunks are witnessed.
    async fn finish(&self, id: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let value = self
                    .call(
                        "python_execution_get",
                        json!({"execution_id":id,"detail":true}),
                    )
                    .await;
                if !matches!(
                    value["status"].as_str(),
                    Some("starting" | "running" | "cancelling")
                ) {
                    return value;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    }
    async fn close(mut self) {
        self.services.cancel_and_join().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn python_and_brokered_commands_own_terminal_sessions() {
    let rig = Rig::start().await;
    let result = rig
        .run(
            r#"
import os
import sys

assert os.getsid(0) == os.getpgrp() == os.getpid()
child = await commands.run([
    sys.executable, "-c",
    "import os; assert os.getsid(0) == os.getpgrp() == os.getpid()",
], check=True)
emit(child.code)
"#,
        )
        .await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["emitted"], json!([0]));
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unavailable_chart_runtime_keeps_plain_python_ready() {
    let rig = Rig::start().await;
    let orientation = rig.call("python_execute_orient", json!({})).await;
    assert_eq!(orientation["ready"], true, "{orientation}");
    let reason = orientation["chart_export_unavailable"].as_str().unwrap();
    let result = rig
        .run("try:\n    display({})\nexcept RuntimeError as error:\n    emit(str(error))")
        .await;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(
        result["emitted"],
        json!([format!("chart export is unavailable: {reason}")])
    );
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_execution_rejects_late_real_callback_frames() {
    let rig = Rig::start().await;
    let done = rig.run("emit(1)").await;
    let id: Ulid = done["execution_id"].as_str().unwrap().parse().unwrap();
    let run = rig.service.0.runs.lock().await.get(&id).cloned().unwrap();
    let before = serde_json::to_value(rig.service.get_record(id).await.unwrap()).unwrap();
    for (method, arguments) in [
        ("call", json!({"server":"a","tool":"write","arguments":{}})),
        ("emit", json!({"value":2})),
    ] {
        let mut stream = tokio::net::UnixStream::connect(rig.service.0.endpoint.socket())
            .await
            .unwrap();
        let mut bytes=serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"method":"python/callback","params":{"execution_id":id,"token":run.token,"method":method,"arguments":arguments}})).unwrap();
        bytes.push(b'\n');
        stream.write_all(&bytes).await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert!(
            matches!(
                reply["error"]["data"]["error"]["code"].as_str(),
                Some("cancelled" | "execution_retired")
            ),
            "{reply}"
        );
    }
    assert!(!rig._dir.path().join("a.writes").exists());
    assert_eq!(
        serde_json::to_value(rig.service.get_record(id).await.unwrap()).unwrap(),
        before
    );
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_python_commands_and_json_work_in_source_checkout() {
    let rig = Rig::start().await;
    let value=rig.run(r#"
import json, pathlib, subprocess
pathlib.Path('example.txt').write_text('needle\n')
found = await commands.rg('--json', 'needle', 'example.txt')
none = await commands.rg('absent', 'example.txt')
quoted = await commands.run(['python3', '-c', 'import sys,json;print(json.dumps(sys.argv[1:]))', 'a b', '$(bad)', '"quoted"', 'snowman ☃', '`literal`'])
pathlib.Path('nested').mkdir()
nested=await commands.run(['python3','-c','import os;print(os.getcwd())'],cwd='nested')
pipeline=await commands.shell("printf 'one\\ntwo\\n' | wc -l")
assert pathlib.Path(nested.stdout.strip())==pathlib.Path.cwd()/'nested'
assert int(pipeline.stdout.strip())==2
git = await commands.git('init', '-q')
assert git.exit_code == 0, (git.stdout, git.stderr)
subprocess.run(['git', 'config', 'user.name', 'fixture'], check=True)
emit({'cwd':str(pathlib.Path.cwd()),'rg':found.exit_code,'none':none.exit_code,
      'argv':quoted.json(),'git':git.exit_code,'matches':[json.loads(row)['type'] for row in found.stdout.splitlines()]})
if (await commands.available('jq')).path:
    result = await commands.jq('.items | map(.n) | add', json_input={'items':[{'n':2},{'n':3}]})
    null = await commands.jq('.', json_input=None)
    emit({'jq':result.json(),'null':null.json()})
try:
    await commands.jq('.', input={'not':'JSON stdin'})
except TypeError:
    emit({'raw_object_rejected':True})
"#).await;
    assert_eq!(value["status"], "completed", "{value}");
    let result = &value["emitted"][0];
    assert_eq!(
        PathBuf::from(result["cwd"].as_str().unwrap()),
        rig.service.0.cwd.canonicalize().unwrap()
    );
    assert_eq!(result["none"], 1);
    assert_eq!(
        result["argv"],
        json!(["a b", "$(bad)", "\"quoted\"", "snowman ☃", "`literal`"])
    );
    assert_eq!(result["rg"], 0);
    assert_eq!(result["git"], 0);
    assert!(
        result["matches"]
            .as_array()
            .unwrap()
            .contains(&json!("match"))
    );
    if value["emitted"].as_array().unwrap().len() == 3 {
        assert_eq!(value["emitted"][1], json!({"jq":5,"null":null}));
    }
    assert_eq!(
        value["emitted"].as_array().unwrap().last().unwrap()["raw_object_rejected"],
        true
    );
    assert!(rig.service.0.cwd.join(".git").is_dir());
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_json_requires_complete_stdout() {
    let rig = Rig::start().await;
    let value = rig
        .run(
            r#"
import pathlib, shlex
calls = pathlib.Path("json-calls")
def capture(extra, stream="stdout", code=0):
    script = f"""
import sys
with open('json-calls', 'a') as log:
    log.write('x')
sys.stdout.write('42')
sys.{stream}.write(' ' * {extra})
sys.exit({code})
"""
    return sh("python3 -c " + shlex.quote(script))

small = capture(0, code=7)
assert small.code == 7 and small.json() == 42
limit = small.retained_limit_bytes
exact = capture(limit - 2)
assert exact.ok and exact.json() == 42
cut = capture(limit - 1)
assert cut.ok and cut.stdout_truncated and cut.out.strip() == '42'
try:
    cut.json()
except ValueError as e:
    assert f"retained {limit} of {limit + 1} bytes" in str(e) and "file" in str(e)
else:
    raise AssertionError("accepted a truncated JSON prefix")
noisy = capture(limit + 1, "stderr")
assert noisy.stderr_truncated and noisy.json() == 42
assert calls.read_text() == 'xxxx'
emit("checked")
"#,
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    assert_eq!(value["emitted"][0], "checked");
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_mcp_servers_preserve_domain_op_ids_schemas_errors_and_media() {
    let rig = Rig::start().await;
    let value = rig
        .run(
            r#"
all_tools=[]
cursor=None
while True:
    page=await mcp.tools('a', cursor)
    all_tools.extend(page.tools)
    cursor=page.next_cursor
    if cursor is None: break
a=await mcp.call('a','echo',{'op_id':42,'payload':{'n':[3,2,1]}})
z=await mcp.call('z','echo',{'op_id':7})
emit({'count':len(all_tools),'a':a.raw,'z':z.structured,'request':a.request_op_id})
try:
    await mcp.call('z','fail',{'op_id':99})
except ToolError as error:
    emit({'error_code':error.code,'hints':error.hints,'result':error.result})
try:
    await mcp.call('a','echo',{'op_id':77,'payload':{'rpc_error':True}})
except ToolError as error:
    emit({'rpc_code':error.result['error']['rpc_code'],'hints':error.hints,'server':error.server,'tool':error.tool})
for form in ['result_unknown','rpc_unknown']:
    try:
        await mcp.call('z','echo',{'op_id':81,'payload':{form:True}})
    except ToolError as error:
        emit({'uncertainty':form,'result':error.result,'hints':error.hints})
"#,
        )
        .await;
    assert_eq!(value["status"], "completed_with_errors", "{value}");
    assert_eq!(value["emitted"][0]["count"], 186);
    assert_eq!(
        value["emitted"][0]["a"]["structuredContent"]["arguments"]["op_id"],
        42
    );
    assert_eq!(value["emitted"][0]["z"]["arguments"]["op_id"], 7);
    assert_eq!(
        value["emitted"][0]["a"]["content"][1]["type"],
        "resource_link"
    );
    assert_eq!(value["emitted"][0]["a"]["_meta"]["preserved"], true);
    assert_eq!(value["emitted"][1]["error_code"], "fixture_rejected");
    assert_eq!(value["children"][2]["status"], "failed");
    assert_eq!(value["emitted"][2]["rpc_code"], -32602);
    assert_eq!(value["emitted"][2]["hints"][0]["method"], "tools/list");
    assert_eq!(value["emitted"][2]["server"], "a");
    assert_eq!(value["emitted"][2]["tool"], "echo");
    assert_eq!(value["children"][4]["status"], "unknown");
    assert_eq!(value["children"][5]["status"], "unknown");
    assert_eq!(
        value["emitted"][3]["result"]["structuredContent"]["status"],
        "unknown"
    );
    assert_eq!(
        value["emitted"][4]["result"]["error"]["data"]["status"],
        "unknown"
    );
    for index in [3, 4] {
        assert_eq!(
            value["emitted"][index]["hints"][0]["params"]["name"],
            "operation_status"
        );
        assert_eq!(
            value["emitted"][index]["hints"][0]["params"]["arguments"]["op_id"],
            81
        );
    }
    // Full discovery reaches >128 tools; runtime remains model-visible first.
    let (defs, _, _) = rig.manager.snapshot();
    assert!(
        defs.iter()
            .any(|d| d.wire.name.ends_with("__python_execute"))
    );
    assert!(
        defs.iter()
            .any(|d| d.wire.name.ends_with("__python_execute_orient"))
    );
    rig.close().await;
}

// Code mode in one call: tools without await, a shell line, a guarded edit, and
// the final expression as the result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_program_calls_tools_runs_shell_edits_files_and_returns_its_last_expression() {
    let rig = Rig::start().await;
    let value = rig
        .run(
            r#"
import pathlib
pathlib.Path('note.txt').write_text('alpha\nbeta\nbeta\n')
plain = tools.a.echo(op_id=1).arguments.op_id
awaited = (await tools.a.echo(op_id=2)).arguments.op_id
shell = sh('printf hi; exit 3')
try:
    sh('echo nope >&2; exit 4', check=True)
except RuntimeError as error:
    checked = str(error)
try:
    fs.replace('note.txt', 'beta', 'gamma')
except ValueError as error:
    refused = str(error)
replaced = fs.replace('note.txt', 'alpha', 'omega')
every = fs.replace('note.txt', 'beta', 'gamma', count=None)
try:
    fs.replace('note.txt', 'absent line', 'x')
except ValueError as error:
    missing = str(error)
emit({'big': 'x' * 200000})
{'plain': plain, 'awaited': awaited, 'shell': [shell.out, shell.code, shell.ok], 'checked': checked,
 'refused': refused, 'replaced': replaced, 'every': every, 'missing': missing,
 'lines': fs.lines('note.txt', 2, 3), 'text': pathlib.Path('note.txt').read_text()}
"#,
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    // The card's lines: each call as `server.tool`, `sh` as its own line, and
    // each fs.replace that wrote as `path`, its first line and the line counts.
    let labels: Vec<&str> = steps_of(&value)
        .into_iter()
        .map(|c| c["label"].as_str().unwrap())
        .collect();
    assert_eq!(
        labels,
        [
            "a.echo",
            "a.echo",
            "printf hi; exit 3",
            "echo nope >&2; exit 4"
        ],
        "{value}"
    );
    assert_eq!(
        value["edits"],
        json!([{"path":"note.txt","line":1,"removed":1,"added":1},
               {"path":"note.txt","line":2,"removed":2,"added":2}]),
        "refused replacements write nothing and list nothing"
    );
    let cell =
        crate::frontends::face_core::python_cell("python_execution_get", "{}", &[], Some(&value))
            .unwrap();
    assert_eq!(cell.steps[0], ("a.echo".to_owned(), "succeeded".to_owned()));
    assert_eq!(
        cell.steps[5],
        ("note.txt:2 \u{2212}2 +2".to_owned(), "edited".to_owned())
    );
    let spilled = &value["emitted"][0];
    assert_eq!(spilled["bytes"], 200_011, "{spilled}");
    let path = spilled["spilled"].as_str().unwrap();
    assert_eq!(std::fs::metadata(path).unwrap().len(), 200_011);
    std::fs::remove_file(path).unwrap();
    let out = &value["emitted"][1];
    assert_eq!(out["plain"], 1);
    assert_eq!(out["awaited"], 2);
    assert_eq!(out["shell"], json!(["hi", 3, false]));
    assert!(
        out["checked"].as_str().unwrap().contains("exited 4\nnope"),
        "{out}"
    );
    assert!(
        out["refused"]
            .as_str()
            .unwrap()
            .contains("expected 1 occurrence(s) of the old text, found 2; nothing was written"),
        "{out}"
    );
    assert_eq!(out["replaced"], 1);
    assert_eq!(out["every"], 2);
    assert!(
        out["missing"].as_str().unwrap().contains("found 0"),
        "{out}"
    );
    assert_eq!(out["lines"], "2\tgamma\n3\tgamma\n");
    assert_eq!(out["text"], "omega\ngamma\ngamma\n");
    rig.close().await;
}

// A script that stops itself is done; one that raises shows its own frames and a
// readable tool error; a wrong argument is named.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exits_tracebacks_tool_errors_and_argument_errors_say_what_happened() {
    let rig = Rig::start().await;
    let stopped = rig.run("emit('done')\nimport sys\nsys.exit(0)").await;
    assert_eq!(stopped["status"], "completed", "{stopped}");
    let raised = rig
        .run("def inner():\n    return {}['missing']\ninner()")
        .await;
    assert_eq!(raised["status"], "failed", "{raised}");
    let text = raised["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|chunk| chunk["text"].as_str())
        .collect::<String>();
    assert!(
        text.contains("line 2, in inner") && text.contains("return {}['missing']"),
        "{text}"
    );
    assert!(
        !text.contains("asyncio") && !text.contains("_main"),
        "only the script's frames: {text}"
    );
    let refused = rig.run("tools.z.fail(op_id=99)").await;
    let text = refused["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|chunk| chunk["text"].as_str())
        .collect::<String>();
    assert!(
        text.contains("ToolError: z.fail: fixture_rejected:"),
        "{text}"
    );
    let unknown = rig
        .call("python_execute", json!({"source":"1","wait":5}))
        .await;
    assert_eq!(
        unknown["error"]["message"],
        "unknown argument \"wait\"; python_execute takes source, inputs, timeout_ms, wait_ms, op_id, host"
    );
    rig.close().await;
}

// The bridge: a server's tools are functions that take keywords or one dict and
// return the tool's data; discovery happens inside the program.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn servers_are_function_namespaces_with_search_describe_and_plain_data() {
    let rig = Rig::start().await;
    // Run the advertised discovery example against this fixture's live catalogue.
    let tools = server::catalogue();
    let description = tools
        .iter()
        .find(|t| t["name"] == "python_execute")
        .unwrap()["description"]
        .as_str()
        .unwrap();
    let example = description
        .split('`')
        .nth(1)
        .unwrap()
        .replace("task status", "echo");
    let discovery = rig.run(&example).await;
    let first = &discovery["emitted"][0][0];
    assert_eq!(first["name"], "echo", "{discovery}");
    assert!(first["signature"].as_str().unwrap().starts_with("echo("));
    let value = rig
        .run(
            r#"
echoed = await tools.a.echo(op_id=42, payload={'n': [3, 2, 1]})
same = await tools.z.echo({'op_id': 7})
try:
    await tools.z.fail(op_id=99)
except ToolError as error:
    failed = [error.server, error.tool, error.code]
try:
    await tools.a.echo({'op_id': 1}, payload=2)
except TypeError as error:
    both = str(error)
try:
    await tools.a.describe('absent')
except AttributeError as error:
    absent = str(error)
listed = await tools.a.tools()
found = await tools.search('echo', limit=3)
described = await tools.a.describe('echo')
timed = await tools.a.echo(op_id=5, _timeout_ms=5000)
emit({'echoed': echoed.arguments, 'same': same.arguments.op_id, 'failed': failed, 'both': both,
      'absent': absent, 'listed': [len(listed), listed[0].name, listed[0].signature],
      'found': [[t.server, t.name] for t in found], 'described': described.signature,
      'timed': timed.arguments, 'bboxy': repr(bboxy)})
"#,
        )
        .await;
    let out = &value["emitted"][0];
    // One nested call failed and was caught; the run says so.
    assert_eq!(value["status"], "completed_with_errors", "{value}");
    assert_eq!(out["echoed"], json!({"op_id":42,"payload":{"n":[3,2,1]}}));
    assert_eq!(out["same"], 7);
    assert_eq!(out["failed"][0], "z");
    assert_eq!(out["failed"][1], "fail");
    assert!(out["both"].as_str().unwrap().contains("not both"));
    assert!(
        out["absent"]
            .as_str()
            .unwrap()
            .contains("a has no tool 'absent'")
    );
    assert_eq!(
        out["listed"][0], 186,
        "every page of the catalogue, read once"
    );
    assert_eq!(out["listed"][1], "echo");
    assert_eq!(out["found"], json!([["a", "echo"], ["z", "echo"]]));
    assert!(out["described"].as_str().unwrap().starts_with("echo("));
    assert_eq!(
        out["timed"],
        json!({"op_id":5}),
        "call options never reach the tool"
    );
    assert!(out["bboxy"].as_str().unwrap().contains("mcp server bboxy"));
    rig.close().await;
}

// keeps: a plugin is one Python object whose methods are what it registered;
// `sql` is a method by convention and returns rows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugins_are_objects_with_methods_and_sql_by_convention() {
    let rig = Rig::start_managed(true).await;
    let value = rig
        .run(
            r#"
found = Plugins("native")
logs = found.my_logs
rows = logs.sql("select 1 where kind = ?", "tool_call")
echoed = logs.echo(text="hi")
try:
    logs.absent()
except AttributeError as error:
    absent = str(error)
try:
    found.nowhere
except AttributeError as error:
    nowhere = str(error)
emit({"names": dir(found), "same": found["my-logs"] is logs, "methods": dir(logs),
      "rows": rows, "first": rows[0].query, "echoed": echoed, "absent": absent,
      "nowhere": nowhere, "doc": logs.sql.__doc__})
"#,
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["emitted"][0];
    assert_eq!(out["names"], json!(["my_logs"]));
    assert_eq!(out["same"], true);
    assert_eq!(out["methods"], json!(["echo", "sql"]));
    assert_eq!(
        out["rows"],
        json!([{"plugin":"my-logs","query":"select 1 where kind = ?","params":["tool_call"]}])
    );
    assert_eq!(out["first"], "select 1 where kind = ?");
    assert_eq!(out["echoed"], json!({"method":"echo","args":{"text":"hi"}}));
    assert!(
        out["absent"]
            .as_str()
            .unwrap()
            .contains("it has: echo, sql")
    );
    assert!(
        out["nowhere"]
            .as_str()
            .unwrap()
            .contains("enabled: my-logs")
    );
    assert!(out["doc"].as_str().unwrap().starts_with("sql(query: str"));
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_outer_output_duplicate_and_restart_never_replay_successful_write() {
    let rig = Rig::start().await;
    let id = Ulid::new();
    let args = json!({"op_id":id,"source":"await mcp.call('a','write', {'op_id':41})\nemit({'done':True})"});
    // Real MCP request; deliberately discard its successful outer response.
    let _ = rig.call("python_execute", args.clone()).await;
    let value = rig.finish(&id.to_string()).await;
    assert_eq!(value["status"], "completed");
    let retry = rig.call("python_execute", args.clone()).await;
    assert_eq!(retry["execution_id"], json!(id));
    let writes = tokio::fs::read_to_string(rig._dir.path().join("a.writes"))
        .await
        .unwrap();
    assert_eq!(writes, "write\n");
    let conflict = rig
        .call(
            "python_execute",
            json!({"op_id":id,"source":"print('different')"}),
        )
        .await;
    assert_eq!(conflict["error"]["code"], "op_id_reused");
    // A reconstructed service sees a persisted completed result, not runnable code.
    rig.service.0.runs.lock().await.remove(&id);
    assert!(rig.service.recover().await.unwrap().is_empty());
    let after = rig.call("python_execute", args).await;
    assert_eq!(after["status"], "completed");
    assert_eq!(
        tokio::fs::read_to_string(rig._dir.path().join("a.writes"))
            .await
            .unwrap(),
        "write\n"
    );
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_timeout_and_grandchild_pipes_leave_other_execution_live() {
    let rig = Rig::start().await;
    let started=rig.call("python_execute",json!({"wait_ms":0,"source":"import subprocess,time\nsubprocess.Popen(['sleep','60'])\nprint('ready',flush=True)\ntime.sleep(60)"})).await;
    let id = started["execution_id"].as_str().unwrap();
    let other = rig.run("emit(6*7)").await;
    assert_eq!(other["emitted"][0], 42);
    let _ = rig
        .call("python_execution_cancel", json!({"execution_id":id}))
        .await;
    let ended = rig.finish(id).await;
    assert_eq!(ended["status"], "cancelled");
    if let Some(pid) = ended["pid"].as_u64() {
        assert_eq!(unsafe { libc::kill(pid as i32, 0) }, -1);
    }
    let short = rig
        .call(
            "python_execute",
            json!({"source":"while True: pass","timeout_ms":100}),
        )
        .await;
    let ended = rig.finish(short["execution_id"].as_str().unwrap()).await;
    assert_eq!(ended["status"], "timed_out");
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalled_mcp_batch_cannot_starve_other_run_or_fresh_proxy_cancel() {
    let rig = Rig::start().await;
    let started=rig.call("python_execute",json!({"wait_ms":0,"source":"import asyncio\nfrom concurrent.futures import ThreadPoolExecutor\nasyncio.get_running_loop().set_default_executor(ThreadPoolExecutor(max_workers=40))\nawait asyncio.gather(*(mcp.call('a','echo',{'payload':{'wait':True}}) for _ in range(32)))"})).await;
    let id = started["execution_id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !rig._dir.path().join("a.waiting").is_file() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let other = rig.run("emit('independent')").await;
    assert_eq!(other["status"], "completed", "{other}");
    let mut stream = tokio::net::UnixStream::connect(rig.service.0.endpoint.socket())
        .await
        .unwrap();
    let mut request=serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"method":"python/proxy","params":{"name":"python_execution_cancel","arguments":{"execution_id":id},"context":null}})).unwrap();
    request.push(b'\n');
    stream.write_all(&request).await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let cancelled: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(
        cancelled["result"]["structuredContent"]["cancel_requested"],
        true
    );
    drop(reader);
    assert_eq!(rig.finish(id).await["status"], "cancelled");
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_pages_and_partial_admission_do_not_corrupt_protocol_or_block_startup() {
    let rig = Rig::start().await;
    let value = rig
        .run("import os\nos.write(1,b'x'*200000)\nos.write(2,b'\\xff'*1000)\nemit({'ok':True})")
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let id = value["execution_id"].as_str().unwrap();
    let mut cursor = Value::Null;
    let mut bytes = 0;
    loop {
        let mut args = json!({"execution_id":id,"detail":true});
        if !cursor.is_null() {
            args["cursor"] = cursor;
        }
        let page = rig.call("python_execution_get", args).await;
        for part in page["output"].as_array().unwrap() {
            if let Some(encoded) = part["base64"].as_str() {
                let exact = STANDARD.decode(encoded).unwrap();
                assert!(std::str::from_utf8(&exact).is_err());
                assert!(exact.iter().all(|b| *b == 0xff));
                bytes += exact.len();
            } else {
                bytes += part["text"].as_str().unwrap().len();
            }
        }
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    assert_eq!(bytes, 201000);
    let damaged = Ulid::new();
    tokio::fs::write(
        rig.service.0.root.join(format!("{damaged}.json")),
        b"{partial",
    )
    .await
    .unwrap();
    tokio::fs::write(
        rig.service.0.root.join(".admit-interrupted.tmp"),
        b"{partial",
    )
    .await
    .unwrap();
    assert!(rig.service.recover().await.unwrap().is_empty());
    assert_eq!(
        rig.service.get_record(damaged).await.unwrap().status,
        "unknown"
    );
    let healthy = rig.run("emit('still usable')").await;
    assert_eq!(healthy["emitted"][0], "still usable");
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_nested_result_is_paged_as_complete_json_and_stdout_budget_is_explicit() {
    let rig = Rig::start().await;
    let value=rig.run("import os\nresponse=await mcp.call('a','echo',{'op_id':501,'payload':'x'*120000})\nassert len(response.structured.arguments.payload)==120000\nos.write(1,b'z'*1200000)").await;
    assert_eq!(value["status"], "completed", "{value}");
    assert!(value["omitted_bytes"].as_u64().unwrap() > 0);
    let id = value["execution_id"].as_str().unwrap();
    let mut cursor = json!("child:0:0");
    let mut bytes = vec![];
    loop {
        let page = rig
            .call(
                "python_execution_get",
                json!({"execution_id":id,"cursor":cursor}),
            )
            .await;
        bytes.extend(
            STANDARD
                .decode(page["data_base64"].as_str().unwrap())
                .unwrap(),
        );
        cursor = page["next_cursor"].clone();
        if cursor.is_null() {
            break;
        }
    }
    let original: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(original["structuredContent"]["arguments"]["op_id"], 501);
    assert_eq!(
        original["structuredContent"]["arguments"]["payload"]
            .as_str()
            .unwrap()
            .len(),
        120000
    );
    assert_eq!(original["content"][1]["type"], "resource_link");
    assert!(
        !original["structuredContent"]["hints"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    rig.close().await;
}

/// A run's receipts without the reminder's attention lookup (worker `_remind`).
fn steps_of(value: &Value) -> Vec<&Value> {
    value["children"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["kind"] != "reminder")
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changed_mcp_catalogue_is_live_without_restarting_python() {
    let rig = Rig::start().await;
    let value=rig.run("import asyncio\nawait mcp.call('a','change',{})\nfor _ in range(100):\n    page=await mcp.tools('a')\n    if page.tools[0].description.endswith(':1'):\n        break\n    await asyncio.sleep(0.01)\nelse:\n    raise AssertionError('list_changed was not consumed')\nadded=await mcp.call('a','added_1',{})\nemit(added.structured.name)").await;
    assert_eq!(value["status"], "completed", "{value}");
    assert_eq!(value["emitted"], json!(["added_1"]));
    assert_eq!(steps_of(&value).len(), 2);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_tool_refreshes_once_before_dispatch_and_never_replays() {
    let rig = Rig::start().await;
    let value=rig.run("await mcp.call('a','change_silent',{})\nadded=await mcp.call('a','added_1',{})\nemit(added.structured.name)\ntry:\n    await mcp.call('a','still_absent',{})\nexcept ToolError as error:\n    emit(error.code)").await;
    assert_eq!(value["status"], "completed_with_errors", "{value}");
    assert_eq!(value["emitted"], json!(["added_1", "tool_unavailable"]));
    assert_eq!(steps_of(&value).len(), 3);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_role_and_grant_change_refreshes_native_tools_for_new_execution() {
    let rig = Rig::start_managed(true).await;
    let path = rig._dir.path().join("context.json");
    let mut context: Value =
        serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
    context["role"] = json!("executor");
    tokio::fs::write(&path, serde_json::to_vec(&context).unwrap())
        .await
        .unwrap();
    let before = rig
        .run("emit({'role':execution.role,'epoch':execution.grant_epoch})")
        .await;
    assert_eq!(before["status"], "completed", "{before}");
    assert_eq!(before["emitted"][0], json!({"role":"executor","epoch":1}));
    let captured = rig.manager.capture();
    let original = rig
        .manager
        .raw_call(
            &captured,
            "native",
            "python_execution_context",
            json!({}),
            None,
            &rig.services.cancel,
        )
        .await
        .unwrap();
    context["role"] = json!("oracle");
    context["grant_epoch"] = json!(2);
    tokio::fs::write(&path, serde_json::to_vec(&context).unwrap())
        .await
        .unwrap();
    rig.manager
        .raw_call(
            &captured,
            "native",
            "python_execution_context",
            json!({"payload":{"refresh_role":true}}),
            None,
            &rig.services.cancel,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let page = rig.manager.tools_page(&captured, "native", 0).unwrap();
            if page["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "native_oracle_only")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let after=rig.run("page=await mcp.tools('native')\nassert any(tool.name=='native_oracle_only' for tool in page.tools)\nresult=await mcp.call('native','native_oracle_only',{})\nemit({'role':execution.role,'epoch':execution.grant_epoch,'pid':result.structured.fixture_pid})").await;
    assert_eq!(after["status"], "completed", "{after}");
    assert_eq!(after["emitted"][0]["role"], "oracle");
    assert_eq!(after["emitted"][0]["epoch"], 2);
    assert_eq!(
        after["emitted"][0]["pid"],
        original["structuredContent"]["fixture_pid"]
    );
    assert_eq!(
        rig.manager.capture()["native"].0,
        captured["native"].0,
        "native process connection restarted"
    );
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_catalogue_b_reply_is_discarded_after_a_b_a_notification() {
    let rig = Rig::start().await;
    let captured = rig.manager.capture();
    let before = rig.manager.tools_page(&captured, "a", 0).unwrap();
    assert!(
        before["tools"][0]["description"]
            .as_str()
            .unwrap()
            .ends_with(":0")
    );
    rig.manager
        .raw_call(
            &captured,
            "a",
            "echo",
            json!({"payload":{"catalogue_aba":true}}),
            None,
            &rig.services.cancel,
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if rig._dir.path().join("a.aba-fresh-list-held").exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // The old B snapshot has completed and the fresh A list is still held.
    // An epoch-blind implementation exposes :1 here and fails deterministically.
    let held = rig.manager.tools_page(&captured, "a", 0).unwrap();
    assert_eq!(
        held["tools"], before["tools"],
        "stale B catalogue was published"
    );
    tokio::fs::write(rig._dir.path().join("a.aba-release"), b"release")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let page = rig.manager.tools_page(&captured, "a", 0).unwrap();
            if page["tools"][0]["description"]
                .as_str()
                .unwrap()
                .ends_with(":2")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        rig.manager.capture()["a"].0,
        captured["a"].0,
        "A-B-A replaced the connection"
    );
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_mcp_timeout_is_unknown_and_sent_only_once() {
    let rig = Rig::start().await;
    let started = tokio::time::Instant::now();
    let value=rig.run("try:\n    await mcp.call('a','echo',{'payload':{'timeout':True}},timeout_ms=50)\nexcept ToolError as error:\n    emit({'code':error.code,'unknown':error.result['error']['unknown'],'op_id':error.request_op_id,'tool':error.tool})").await;
    assert!(started.elapsed() < Duration::from_secs(2), "{value}");
    assert_eq!(value["status"], "completed_with_errors", "{value}");
    assert_eq!(value["children"][0]["status"], "unknown");
    assert_eq!(value["emitted"][0]["code"], "timeout");
    assert_eq!(value["emitted"][0]["unknown"], true);
    assert_eq!(value["emitted"][0]["op_id"], value["children"][0]["id"]);
    assert_eq!(value["emitted"][0]["tool"], "echo");
    assert_eq!(
        tokio::fs::read_to_string(rig._dir.path().join("a.timeout-dispatches"))
            .await
            .unwrap(),
        "dispatch\n"
    );
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnected_server_keeps_unknown_receipt_and_cannot_replay_on_replacement() {
    let rig = Rig::start().await;
    let value=rig.run("import asyncio\ntry:\n    await mcp.call('a','crash',{})\nexcept ToolError as error:\n    emit({'unknown':error.result['error']['unknown'],'hints':error.hints,'execution_id':execution.execution_id})\nawait asyncio.sleep(1)\ntry:\n    await mcp.call('a','write',{})\nexcept ToolError as error:\n    emit({'replacement':error.result['error']['code']})").await;
    assert_eq!(value["status"], "completed_with_errors", "{value}");
    assert_eq!(value["children"][0]["status"], "unknown");
    assert_eq!(value["emitted"][0]["unknown"], true);
    assert_eq!(value["emitted"][0]["execution_id"], value["execution_id"]);
    assert!(!value["emitted"][0]["hints"].as_array().unwrap().is_empty());
    assert!(matches!(
        value["emitted"][1]["replacement"].as_str(),
        Some("server_generation_changed" | "server_unavailable")
    ));
    assert!(!rig._dir.path().join("a.writes").exists());
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_source_and_knowledge_stay_separate_and_revocation_fences_effects() {
    let rig = Rig::start_managed(true).await;
    let value=rig.run("import pathlib\npathlib.Path('source-only.txt').write_text('source')\nemit({'cwd':str(pathlib.Path.cwd()),'kb':execution.knowledge_binding.path,'workspace':workspace})").await;
    assert_eq!(value["status"], "completed", "{value}");
    assert!(
        rig._dir
            .path()
            .join("implementation/source-only.txt")
            .is_file()
    );
    assert!(!rig._dir.path().join("knowledge/source-only.txt").exists());
    assert_eq!(value["emitted"][0]["workspace"]["state"], "in_use");
    let started=rig.call("python_execute",json!({"wait_ms":0,"source":"import asyncio\nemit('admitted')\nawait asyncio.sleep(0.5)\nawait mcp.call('a','write',{})"})).await;
    let id: Ulid = started["execution_id"].as_str().unwrap().parse().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if !rig.service.get_record(id).await.unwrap().emitted.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let path = rig._dir.path().join("context.json");
    let mut context: Value =
        serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
    context["grant_epoch"] = json!(2);
    context["workspace"]["revision"] = json!(2);
    tokio::fs::write(&path, serde_json::to_vec(&context).unwrap())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if rig.service.get_record(id).await.unwrap().status == "failed" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(!rig._dir.path().join("a.writes").exists());
    let hidden = rig
        .call("python_execution_get", json!({"execution_id":id}))
        .await;
    assert_eq!(hidden["error"]["code"], "execution_context_changed");
    let remote = context;
    let mut remote = remote;
    remote["target"] = json!({"kind":"ssh","host":"fixture.invalid"});
    tokio::fs::write(&path, serde_json::to_vec(&remote).unwrap())
        .await
        .unwrap();
    let admitted = rig
        .call(
            "python_execute",
            json!({"source":"emit('must not execute remotely')"}),
        )
        .await;
    let execution: Ulid = admitted["execution_id"].as_str().unwrap().parse().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let r = rig.service.get_record(execution).await.unwrap();
            if r.status == "failed" {
                assert_eq!(r.error.unwrap()["error"]["code"], "unsupported_target");
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_native_bridge_cannot_drop_guard_metadata_and_fall_back_to_standalone() {
    let rig = Rig::start_managed(true).await;
    let path = rig._dir.path().join("context.json");
    let mut context: Value =
        serde_json::from_slice(&tokio::fs::read(&path).await.unwrap()).unwrap();
    context["_transport_guard_version"] = json!(0);
    tokio::fs::write(&path, serde_json::to_vec(&context).unwrap())
        .await
        .unwrap();
    let refused = rig
        .call("python_execute", json!({"source":"emit('must not start')"}))
        .await;
    assert_eq!(
        refused["error"]["code"], "native_context_unavailable",
        "{refused}"
    );
    assert!(rig.service.0.runs.lock().await.is_empty());
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_arguments_do_not_create_execution_and_concurrent_duplicates_share_one_admission() {
    let rig = Rig::start().await;
    for args in [
        json!({"source":"emit(1)","timeout_ms":"bad"}),
        json!({"source":"emit(1)","extra":true}),
        json!({"source":"emit(1)","op_id":Ulid::nil()}),
    ] {
        let error = rig.call("python_execute", args).await;
        assert_eq!(error["error"]["code"], "invalid_arguments");
    }
    assert!(rig.service.0.runs.lock().await.is_empty());
    let id = Ulid::new();
    let args = json!({"op_id":id,"source":"await mcp.call('a','write',{})"});
    let (a, b) = tokio::join!(
        rig.call("python_execute", args.clone()),
        rig.call("python_execute", args)
    );
    assert_eq!(a["execution_id"], json!(id));
    assert_eq!(b["execution_id"], json!(id));
    assert_eq!(rig.finish(&id.to_string()).await["status"], "completed");
    assert_eq!(
        tokio::fs::read_to_string(rig._dir.path().join("a.writes"))
            .await
            .unwrap(),
        "write\n"
    );
    rig.close().await;
}

#[cfg(feature = "acp-agent")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_shared_relay_forwards_live_catalogue_notifications() {
    let mut rig = Rig::start().await;
    let relay = crate::mcp::relay::Relay::shared(rig.manager.clone(), &mut rig.services)
        .await
        .unwrap();
    let config = relay
        .servers
        .iter()
        .find(|server| server["name"] == "a")
        .unwrap();
    let mut stream = tokio::net::UnixStream::connect(config["args"][1].as_str().unwrap())
        .await
        .unwrap();
    stream
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\",\"params\":{}}\n")
        .await
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    assert!(serde_json::from_str::<Value>(&line).unwrap()["result"]["tools"].is_array());
    let result = rig
        .manager
        .raw_call(
            &rig.manager.capture(),
            "a",
            "change",
            json!({}),
            None,
            &rig.services.cancel,
        )
        .await
        .unwrap();
    assert_ne!(result["isError"], true);
    line.clear();
    tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["method"],
        "notifications/tools/list_changed"
    );
    drop(reader);
    rig.close().await;
}

#[cfg(feature = "acp-agent")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acp_shared_relay_runs_python_and_reconnects_without_retiring_other_clients() {
    let mut rig = Rig::start().await;
    let relay = crate::mcp::relay::Relay::shared(rig.manager.clone(), &mut rig.services)
        .await
        .unwrap();
    let config = relay
        .servers
        .iter()
        .find(|s| s["name"] == "bboxy_python")
        .unwrap();
    let socket = PathBuf::from(config["args"][1].as_str().unwrap());
    let request = |method: &str, params: Value| json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
    async fn rpc(socket: &std::path::Path, request: Value) -> Value {
        let mut stream = tokio::net::UnixStream::connect(socket).await.unwrap();
        let mut bytes = serde_json::to_vec(&request).unwrap();
        bytes.push(b'\n');
        stream.write_all(&bytes).await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut reply = String::new();
        reader.read_line(&mut reply).await.unwrap();
        serde_json::from_str::<Value>(&reply).unwrap()["result"].clone()
    }
    let tools = rpc(&socket, request("tools/list", json!({}))).await;
    assert!(
        tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "python_execute")
    );
    // A second real ACP-facing transport works after the first disconnect.
    let started=rpc(&socket,request("tools/call",json!({"name":"python_execute","arguments":{"source":"result=await mcp.call('z','echo',{'op_id':55})\nemit(result.structured.arguments)"}}))).await;
    let id = started["structuredContent"]["execution_id"]
        .as_str()
        .unwrap();
    let value = rig.finish(id).await;
    assert_eq!(value["status"], "completed", "{value}");
    assert_eq!(value["emitted"][0]["op_id"], 55);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn short_execution_returns_result_in_one_call_and_utf8_has_no_base64() {
    let rig = Rig::start().await;
    let value = rig
        .call(
            "python_execute",
            json!({"source":"print('hello')\nemit(1)"}),
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    assert_eq!(value["result"], 1);
    assert_eq!(value["output"], "hello\n");
    let detail = rig.finish(value["execution_id"].as_str().unwrap()).await;
    assert_eq!(detail["exit_code"], 0);
    assert_eq!(detail["emitted"], json!([1]));
    for chunk in detail["output"].as_array().unwrap() {
        assert!(chunk.get("base64").is_none(), "{chunk}");
    }
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uncaught_tool_error_keeps_structured_code_message_and_original_operation() {
    let rig = Rig::start().await;
    let value = rig.run("await mcp.call('z','fail',{})").await;
    assert_eq!(value["status"], "failed", "{value}");
    assert_eq!(value["error"]["code"], "fixture_rejected");
    assert_eq!(value["error"]["message"], "correct the payload");
    assert_eq!(value["error"]["op_id"], value["children"][0]["id"]);
    assert_eq!(value["error"]["tool"], "fail");
    assert_eq!(value["error"]["server"], "z");
    rig.close().await;
}

// Fake time makes a 60-second worker and the actual request cap unattended and fast.
#[tokio::test]
async fn sixty_second_worker_wait_is_capped_and_get_wait_observes_completion() {
    let rig = Rig::start().await;
    let done = rig.run("emit(1)").await;
    let id: Ulid = done["execution_id"].as_str().unwrap().parse().unwrap();
    let run = rig.service.0.runs.lock().await.get(&id).unwrap().clone();
    run.record.lock().await.status = "running".into();
    tokio::time::pause();
    let worker = run.clone();
    let completion = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(60)).await;
        worker.record.lock().await.status = "completed".into();
        worker.finished.notify_waiters();
    });
    let started = tokio::time::Instant::now();
    let first = rig
        .service
        .dispatch(
            "python_execution_get",
            json!({"execution_id":id,"wait_ms":60000,"detail":true}),
            None,
            None,
            None,
        )
        .await;
    assert_eq!(first["structuredContent"]["status"], "running", "{first}");
    assert!(started.elapsed() <= Duration::from_millis(MAX_WAIT_MS));
    assert!(first["structuredContent"]["next_cursor"].is_string());
    tokio::time::advance(Duration::from_secs(20)).await;
    let second_start = tokio::time::Instant::now();
    let second = rig
        .service
        .dispatch(
            "python_execution_get",
            json!({"execution_id":id,"wait_ms":25000}),
            None,
            None,
            None,
        )
        .await;
    assert_eq!(
        second["structuredContent"]["status"], "completed",
        "{second}"
    );
    assert!(second_start.elapsed() <= Duration::from_millis(MAX_WAIT_MS));
    assert!(started.elapsed() >= Duration::from_secs(60));
    assert!(started.elapsed() <= Duration::from_millis(60_010));
    completion.await.unwrap();
    tokio::time::resume();
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_tokens_receive_optional_notifications_and_control_remains_available() {
    let rig = Rig::start().await;
    let mut stream = tokio::net::UnixStream::connect(rig.service.0.endpoint.socket())
        .await
        .unwrap();
    let request = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"python_execute","arguments":{"source":"import asyncio\nawait asyncio.sleep(0.2)\nemit(9)","wait_ms":1000},"_meta":{"progressToken":"test-progress"}}});
    stream
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
    stream
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n")
        .await
        .unwrap();
    let mut reader = BufReader::new(stream);
    let mut progress = false;
    let mut ping = false;
    loop {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        if value["method"] == "notifications/progress" {
            assert_eq!(value["params"]["progressToken"], "test-progress");
            progress = true;
        } else if value["id"] == 2 {
            ping = true;
        } else if value["id"] == 1 {
            assert_eq!(value["result"]["structuredContent"]["result"], 9);
            break;
        }
    }
    assert!(progress && ping);
    drop(reader);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attention_routes_by_class_and_focus_survives_a_fresh_worker() {
    let rig = Rig::start().await;
    let first = rig
        .run(
            r#"
from unittest.mock import Mock
bboxy = Mock()
bboxy.attention_get.return_value = {"policy": {"rules": []}}
assert attention.list() == []
attention.watch("channels/builds", kind="event")
attention.set("channels/builds", "digest")
attention.forget("channels/builds", kind="event")
assert [c.args[0] for c in bboxy.attention_set.call_args_list] == [
    {"destination": "channels/builds", "class": kind, "mode": mode}
    for kind, mode in [("event", "wake"), ("conversation", "digest"), ("event", "default")]
]
assert focus.get() is None
assert focus.set("  fix latency ") == "fix latency"
"#,
        )
        .await;
    assert_eq!(first["status"], "completed", "{first}");
    let second = rig
        .run("assert focus.get() == 'fix latency'\nfocus.clear()\nfocus.clear()\nassert focus.get() is None")
        .await;
    assert_eq!(second["status"], "completed", "{second}");
    rig.close().await;
}

// G5 of research/event-driven-swarm-review: one call names every wake source.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wakes_view_lists_rules_cron_and_waking_watches_in_one_call() {
    let (wake, _inbox) = mpsc::channel(4);
    let dir = tempfile::tempdir().unwrap();
    let rig = Rig::start_with_completion(dir, SessionId::new(), true, Some(wake)).await;
    let added = rig
        .call(
            "cron",
            json!({"schedule":"@daily","prompt":"check the build"}),
        )
        .await;
    let id = added["id"].as_str().expect("job id").to_owned();
    let value = rig
        .run(
            r#"
from unittest.mock import Mock
bboxy = Mock()
bboxy.attention_get.return_value = {
    "always_wake": ["operator_conversation"], "defaults": {"event": "inbox"}, "muted": False,
    "policy": {"rules": [{"destination": "channels/builds", "class": "event", "mode": "wake"}]},
    "tasks": [{"path": "tasks/a"}]}
watch(store, "ci")
watch(store, "quiet", wake=False)
view = attention.wakes()
{"always": view.always, "event": view.defaults.event, "rules": [r.destination for r in view.rules],
 "tasks": [t.path for t in view.tasks], "cron": [(j.id, j.schedule, j.prompt) for j in view.cron],
 "watches": [w.key for w in view.watches], "runs": view.runs, "muted": view.muted, "mail": "mail_wait" in view.mail}
"#,
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["emitted"][0];
    assert_eq!(out["always"], json!(["operator_conversation"]));
    assert_eq!(out["event"], "inbox");
    assert_eq!(out["rules"], json!(["channels/builds"]));
    assert_eq!(out["tasks"], json!(["tasks/a"]));
    assert_eq!(out["cron"], json!([[id, "@daily", "check the build"]]));
    assert_eq!(
        out["watches"],
        json!(["ci"]),
        "a watch that cannot wake is not a wake source"
    );
    assert_eq!(out["runs"], json!([]));
    assert_eq!(out["muted"], false);
    assert_eq!(out["mail"], true);
    rig.close().await;
}

// G4: one worker in one call, and the refusing step is named with nothing after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swarm_spawn_prepares_launches_and_delegates_and_names_the_refusing_step() {
    let rig = Rig::start().await;
    let value = rig
        .run(
            r#"
class Fake:
    """The mux's tools, scripted: a workspace that becomes ready on the second read."""
    def __init__(self, final="ready", spawn=True):
        self.final, self.spawn, self.calls, self.reads = final, spawn, [], 0
    def workspace_prepare(self, **asked):
        self.calls.append(("prepare", asked))
        return {"workspace": {"workspace_id": "W", "revision": 1, "state": "preparing"}}
    def workspace_get(self, workspace_id):
        self.reads += 1
        state = "preparing" if self.reads < 2 else self.final
        return {"workspace": {"workspace_id": "W", "revision": 2, "state": state, "error": None if state == "ready" else "git_failed"}}
    def python_execution_context(self):
        return {"swarm_id": "S"}
    def seat_spawn(self, **asked):
        self.calls.append(("spawn", asked))
        if not self.spawn: raise RuntimeError("rejected: tool requires oracle-class authority\n  hint")
        return {"status": "applied", "seat_id": "E"}
    def task_delegate(self, task_path, seat_id):
        self.calls.append(("delegate", task_path, seat_id)); return {"task_status": "claimed"}
good = Fake(); done = swarm.spawn("tasks/a", name="a", base="abc", server=good)
bad = Fake(final="failed"); failed = swarm.spawn("tasks/a", server=bad)
worker = Fake(spawn=False); refused = swarm.spawn("tasks/a", server=worker)
{"done": [done.spawned, done.seat_id, done.workspace_id, [s.step for s in done.steps]], "calls": good.calls,
 "failed": [failed.spawned, failed.seat_id, [(s.step, s.ok, s.detail) for s in failed.steps], [c[0] for c in bad.calls]],
 "refused": [refused.spawned, refused.steps[-1], [c[0] for c in worker.calls]]}
"#,
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["emitted"][0];
    assert_eq!(
        out["done"],
        json!([
            true,
            "E",
            "W",
            [
                "workspace_prepare",
                "workspace_ready",
                "seat_spawn",
                "task_delegate"
            ]
        ])
    );
    assert_eq!(
        out["calls"],
        json!([
            ["prepare", {"task_path": "tasks/a", "base": "abc"}],
            ["spawn", {"swarm_id": "S", "workspace": {"id": "W", "expected_revision": 2},
                "approved_profile": "bboxy450-harness", "harness_profile": "codex", "role": "executor", "name": "a"}],
            ["delegate", "tasks/a", "E"]
        ])
    );
    assert_eq!(
        out["failed"],
        json!([
            false,
            null,
            [
                ["workspace_prepare", true, "preparing"],
                [
                    "workspace_ready",
                    false,
                    "workspace is failed, not ready: git_failed"
                ]
            ],
            ["prepare"]
        ])
    );
    assert_eq!(
        out["refused"],
        json!([false, {"step": "seat_spawn", "ok": false, "detail": "rejected: tool requires oracle-class authority"},
            ["prepare", "spawn"]])
    );
    rig.close().await;
}

// A repeated spawn after a lost reply starts nothing, and a wait returns when the
// task settles or its time is up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swarm_spawn_is_safe_to_repeat_and_wait_returns_when_the_task_settles() {
    let rig = Rig::start().await;
    let value = rig
        .run(
            r#"
class Fake:
    def __init__(self, states):
        self.states, self.calls = list(states), []
    def task_status(self, task_path):
        self.calls.append("status")
        state = self.states.pop(0) if len(self.states) > 1 else self.states[0]
        return {"metadata": {"status": state, "assignee": None if state == "open" else "seat:E"}}
    def workspace_prepare(self, **asked):
        self.calls.append("prepare")
        return {"workspace": {"workspace_id": "W", "revision": 1, "state": "ready"}}
    def python_execution_context(self):
        return {"swarm_id": "S"}
    def seat_spawn(self, **asked):
        self.calls.append("spawn"); return {"seat_id": "E"}
    def task_delegate(self, task_path, seat_id):
        self.calls.append("delegate"); return {"task_status": "claimed"}
fresh = Fake(["open"]); first = swarm.spawn("tasks/a", server=fresh)
owned = Fake(["claimed"]); again = swarm.spawn("tasks/a", server=owned)
slow = Fake(["claimed", "claimed", "reported"]); settled = swarm.wait("tasks/a", every=0.01, server=slow)
stuck = Fake(["claimed"]); late = swarm.wait("tasks/a", timeout=0.05, every=0.01, server=stuck)
{"first": [first.spawned, first.already, fresh.calls],
 "again": [again.spawned, again.already, again.seat_id, again.steps[0].detail, owned.calls],
 "settled": [settled.status, settled.settled, slow.calls],
 "late": [late.status, late.settled, late.waited >= 0.05]}
"#,
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["emitted"][0];
    assert_eq!(
        out["first"],
        json!([true, false, ["status", "prepare", "spawn", "delegate"]])
    );
    assert_eq!(
        out["again"],
        json!([false, true, "E", "already claimed, owned by E", ["status"]])
    );
    assert_eq!(
        out["settled"],
        json!(["reported", true, ["status", "status", "status"]])
    );
    assert_eq!(out["late"], json!(["claimed", false, true]));
    rig.close().await;
}

// The goal stays in view: a run's result carries `focus` at most every two
// minutes, never on the runs in between, and again once the time has passed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn focus_hint_rides_on_results_at_most_every_two_minutes() {
    // Backdates the throttle marker: the next result is due a reminder.
    const AGE: &str = "import os\nos.utime(os.path.join(store._directory, '.reminded'), (0, 0))";
    let rig = Rig::start().await;
    let first = rig.run("1").await;
    assert!(
        first["reminder"].get("focus").is_none(),
        "no focus, no field: {first}"
    );
    let set = rig.run("focus.set('ship the release')").await;
    assert_eq!(set["reminder"]["focus"], "ship the release", "{set}");
    // The attention lookup keeps a receipt but never changes how the run ended.
    assert_eq!(set["status"], "completed", "{set}");
    assert!(
        set["children"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["kind"] == "reminder"),
        "{set}"
    );
    let soon = rig.run("2").await;
    assert!(soon["reminder"].is_null(), "shown a moment ago: {soon}");
    let aged = rig.run(AGE).await;
    assert_eq!(
        aged["reminder"]["focus"], "ship the release",
        "two minutes passed: {aged}"
    );
    // What the model reads carries it as a top-level field.
    let lean = rig
        .call(
            "python_execution_get",
            json!({"execution_id": aged["execution_id"]}),
        )
        .await;
    assert_eq!(lean["focus"], "ship the release", "{lean}");
    assert!(
        lean.get("steps").is_none() && lean["calls"] == 0,
        "the lookup is not a step: {lean}"
    );
    let failed = rig.run(&format!("{AGE}\nraise ValueError('x')")).await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(
        failed["reminder"]["focus"], "ship the release",
        "a failed run reminds too: {failed}"
    );
    let cleared = rig.run(&format!("{AGE}\nfocus.clear()")).await;
    assert!(cleared["reminder"].get("focus").is_none(), "{cleared}");
    rig.close().await;
}

// One call fetches and keeps; a later call, in a fresh interpreter, filters. The
// data stays in the session's files and the result names only what was written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_keeps_values_between_executions_and_lists_what_a_run_wrote() {
    let rig = Rig::start().await;
    let first = rig
        .run("store['rows'] = [{'n': n, 'even': n % 2 == 0} for n in range(1000)]\nstore['scratch'] = 1\nstore['scratch'] = {'a': [1, 2]}\nstore['gone'] = 1\ndel store['gone']")
        .await;
    assert_eq!(first["status"], "completed", "{first}");
    assert_eq!(first["emitted"], json!([]), "the data did not come back");
    let file = rig.service.0.root.join("state/rows.json");
    let bytes = tokio::fs::metadata(&file).await.unwrap().len();
    assert_eq!(
        first["stored"],
        json!([{"key":"rows","bytes":bytes},{"key":"scratch","bytes":13}])
    );
    let second = rig
        .run(
            r#"
import os
def raised(kind, action):
    try:
        action()
    except kind as error:
        return str(error)
def write(key, value):
    store[key] = value
{
    "filtered": [row.n for row in store["rows"] if row.even and row.n % 250 == 0],
    "has": ["rows" in store, "gone" in store],
    "keys": store.keys(),
    "path": [store.path("rows"), os.path.getsize(store.path("rows"))],
    "scratch": store["scratch"],
    "default": store.get("absent", 7),
    "missing": raised(KeyError, lambda: store["absent"]),
    "path_key": os.path.dirname(store.path("../escape")) == os.path.dirname(store.path("rows")),
    "bad_key": raised(ValueError, lambda: store.path("x" * 129)),
    "not_json": raised(TypeError, lambda: write("odd", {1, 2})),
    "too_large": raised(ValueError, lambda: write("big", "x" * (64 * 1024 * 1024))),
    "after_refusals": store.keys(),
}
"#,
        )
        .await;
    assert_eq!(second["status"], "completed", "{second}");
    assert_eq!(second["stored"], json!([]), "this run wrote nothing");
    let out = &second["emitted"][0];
    assert_eq!(out["filtered"], json!([0, 250, 500, 750]));
    assert_eq!(out["has"], json!([true, false]));
    assert_eq!(out["keys"], json!(["rows", "scratch"]));
    assert_eq!(out["path"], json!([file, bytes]));
    assert_eq!(out["scratch"], json!({"a":[1,2]}));
    assert_eq!(out["default"], 7);
    assert_eq!(out["missing"], "'absent'");
    assert!(
        out["bad_key"]
            .as_str()
            .unwrap()
            .contains("1 to 128 characters"),
        "{out}"
    );
    assert_eq!(
        out["path_key"], true,
        "a path-like key stays inside the store: {out}"
    );
    assert!(out["not_json"].as_str().unwrap().contains("set"), "{out}");
    let too_large = out["too_large"].as_str().unwrap();
    assert!(
        too_large.contains("67108866 bytes") && too_large.contains("64 MiB"),
        "{too_large}"
    );
    assert_eq!(out["after_refusals"], json!(["rows", "scratch"]));
    let third = rig
        .run("store['kept'] = 1\nstore.clear()\n[store.keys(), len(store)]")
        .await;
    assert_eq!(third["emitted"][0], json!([[], 0]), "{third}");
    assert_eq!(third["stored"], json!([]));
    assert!(!file.exists());
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_startup_removes_temporary_files_and_preserves_values() {
    let dir = tempfile::tempdir().unwrap();
    let session = SessionId::new();
    let state = dir
        .path()
        .join("sessions")
        .join(session.to_string())
        .join("python/state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("kept.json"), b"1").unwrap();
    std::fs::write(state.join("interrupted.tmp"), b"partial").unwrap();

    let rig = Rig::start_in(dir, session, false).await;
    let read = rig.run("store['kept']").await;
    assert_eq!(read["emitted"], json!([1]));
    assert!(!state.join("interrupted.tmp").exists());
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_budget_counts_existing_files_and_serializes_publishers() {
    let rig = Rig::start().await;
    let state = rig.service.0.root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    // Sparse legacy files exercise the production limit without writing hundreds
    // of MiB. Leave exactly one byte for a concurrent publisher to claim.
    for (index, bytes) in [64 << 20, 64 << 20, 64 << 20, (64 << 20) - 1]
        .into_iter()
        .enumerate()
    {
        std::fs::File::create(state.join(format!("legacy{index}.json")))
            .unwrap()
            .set_len(bytes)
            .unwrap();
    }

    let (a, b) = tokio::join!(rig.run("store['a'] = 1"), rig.run("store['b'] = 2"));
    let (winner, refused) = if a["status"] == "completed" {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(winner["status"], "completed", "{winner}");
    assert_eq!(refused["status"], "failed", "{refused}");
    assert!(
        refused["output"]
            .to_string()
            .contains("session budget is 268435456 bytes"),
        "{refused}"
    );
    let key = winner["stored"][0]["key"].as_str().unwrap();
    let original = state.join(format!("{key}.json"));
    let value = std::fs::read(&original).unwrap();

    let oversized = rig.run(&format!("store['{key}'] = 99")).await;
    assert_eq!(oversized["status"], "failed", "{oversized}");
    assert_eq!(std::fs::read(original).unwrap(), value);
    let result = rig
        .run(&format!("store['{key}'] = 3\nstore['{key}']"))
        .await;
    assert_eq!(result["emitted"], json!([3]));
    assert_eq!(std::fs::read_dir(state).unwrap().count(), 5);
    rig.close().await;
}

// What a model reads by default: the answer and what went wrong, without the
// context, receipts, digests, pid or cursors of the full record.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn default_result_is_lean_and_detail_keeps_the_full_record() {
    let rig = Rig::start().await;
    let keys = |value: &Value| {
        value
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>()
    };
    let one = rig
        .call(
            "python_execute",
            json!({"source":"store['n'] = [1, 2, 3]\nprint('seen')\ntools.a.echo(op_id=1)['arguments']['op_id'] + 41"}),
        )
        .await;
    assert_eq!(
        keys(&one),
        [
            "execution_id",
            "status",
            "result",
            "output",
            "stored",
            "duration_ms",
            "calls",
            "steps"
        ],
        "{one}"
    );
    assert_eq!(one["steps"], json!([["a.echo", "succeeded"]]));
    assert_eq!(one["status"], "completed");
    assert_eq!(one["result"], 42, "one emitted value is the result itself");
    assert_eq!(one["output"], "seen\n");
    assert_eq!(one["stored"], json!([{"key":"n","bytes":9}]));
    assert_eq!(one["calls"], 1);
    assert!(one["duration_ms"].is_u64());
    let id = one["execution_id"].as_str().unwrap();
    let again = rig
        .call("python_execution_get", json!({"execution_id":id}))
        .await;
    assert_eq!(again, one, "get returns the same lean shape");
    let detail = rig
        .call(
            "python_execution_get",
            json!({"execution_id":id,"detail":true}),
        )
        .await;
    assert_eq!(detail["emitted"], json!([42]));
    assert_eq!(detail["output"][0]["stream"], "stdout");
    assert_eq!(detail["children"][0]["tool"], "echo");
    assert!(detail["children"][0]["arguments_digest"].is_string());
    assert!(detail["context"].is_object() && detail["pid"].is_u64());
    assert_eq!(detail["exit_code"], 0);
    assert_eq!(detail["duration_ms"], one["duration_ms"]);
    assert!(
        one.to_string().len() * 3 < detail.to_string().len(),
        "lean {} bytes, detail {} bytes",
        one.to_string().len(),
        detail.to_string().len()
    );
    let many = rig
        .call("python_execute", json!({"source":"emit(1)\nemit('two')"}))
        .await;
    assert_eq!(many["result"], json!([1, "two"]));
    let silent = rig.call("python_execute", json!({"source":"x = 1"})).await;
    assert_eq!(
        keys(&silent),
        ["execution_id", "status", "duration_ms", "calls"],
        "{silent}"
    );
    let raised = rig
        .call(
            "python_execute",
            json!({"source":"def inner():\n    return {}['missing']\ninner()"}),
        )
        .await;
    assert_eq!(raised["status"], "failed");
    assert_eq!(
        raised["error"],
        json!({"code":"python_failed","message":"KeyError: 'missing'"})
    );
    assert!(
        raised["output"]
            .as_str()
            .unwrap()
            .contains("line 2, in inner")
    );
    let refused = rig
        .call(
            "python_execute",
            json!({"source":"try:\n    tools.z.fail(op_id=1)\nexcept ToolError:\n    pass\ntools.z.fail(op_id=2)"}),
        )
        .await;
    assert_eq!(refused["status"], "failed");
    assert_eq!(refused["error"]["code"], "fixture_rejected");
    assert_eq!(refused["error"]["message"], "correct the payload");
    assert_eq!(refused["error"]["server"], "z");
    assert_eq!(refused["error"]["tool"], "fail");
    assert_eq!(
        refused["error"]["raised"],
        "ToolError: z.fail: fixture_rejected: correct the payload"
    );
    assert!(refused["error"].get("hints").is_none());
    assert_eq!(refused["calls"], 2);
    assert_eq!(refused["failed_calls"], 2);
    let exited = rig
        .call(
            "python_execute",
            json!({"source":"import sys\nsys.exit(3)"}),
        )
        .await;
    assert_eq!(exited["error"]["exit_code"], 3, "{exited}");
    // Output that does not fit one page is cut, and says where to continue.
    let long = rig
        .call(
            "python_execute",
            json!({"source":"import os\nfor _ in range(40):\n    os.write(1, b'y' * 8000)"}),
        )
        .await;
    let mut text = long["output"].as_str().unwrap().to_owned();
    let mut cursor = long["next_cursor"].clone();
    assert!(cursor.is_string(), "{long}");
    while !cursor.is_null() {
        let page = rig
            .call(
                "python_execution_get",
                json!({"execution_id":long["execution_id"],"cursor":cursor}),
            )
            .await;
        text.push_str(page["output"].as_str().unwrap());
        cursor = page["next_cursor"].clone();
    }
    assert_eq!(text.len(), 320_000);
    let invalid = rig
        .call(
            "python_execution_get",
            json!({"execution_id":id,"detail":"yes"}),
        )
        .await;
    assert_eq!(invalid["error"]["code"], "invalid_arguments");
    rig.close().await;
}

// What a run did is a query: every nested MCP call and shell command is a row of
// `calls`, with the redacted arguments that were asked, its status, exit code and
// wall time, and the run is a row of `runs`. A later call in the same run is
// picked up by the next look; an oversized argument is cut, not copied. The
// control is the cleaned record: its rows go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sql_lists_every_nested_call_and_command_of_a_run() {
    let rig = Rig::start().await;
    let out = rig
        .run(
            r#"
sh('echo calls-probe')
sh('exit 3')
tools.a.echo(op_id=5, payload={'n': [3, 2, 1]})
sessions = os.path.dirname(os.path.dirname(os.path.dirname(_launch["state"])))
me = execution.execution_id
columns = ("select seq, kind, server, tool, label, status, exit_code, json_extract(arguments, '$.argv[2]') line, "
           "json_extract(arguments, '$.payload.n[0]') n, duration_ms is not null timed, "
           "abs(started_ms - ?) < 600000 dated from calls where execution = ? order by seq")
first = Sql(sessions, {})(columns, int(time.time() * 1000), me)
run = sql("select session = ? mine, status, calls, started_ms > 0 dated from runs where execution = ?", sql._sessions and
          os.path.basename(os.path.dirname(os.path.dirname(_launch["state"]))), me)
sh('true', input='x' * 9000)
later = Sql(sessions, {})("select seq, label, json_extract(arguments, '$.bytes') > 9000 cut, "
                          "length(arguments) < 5000 bounded from calls where execution = ? and seq = 3", me)
names = {table.name: table.about != "" for table in sql.tables() if table.name in ("runs", "calls", "run_dirs")}
assert sql("select tool from mcp_calls where execution=?", me)[0].tool == "echo"
record = os.path.join(os.path.dirname(_launch["state"]), me + ".json")
kept = record + ".kept"
os.rename(record, kept)
gone = Sql(sessions, {})("select (select count(*) from calls where execution = ?) calls, "
                         "(select count(*) from runs where execution = ?) runs", me, me)
os.rename(kept, record)
{"first": first, "run": run, "later": later, "names": names, "gone": gone}
"#,
        )
        .await;
    let out = &out["emitted"][0];
    assert_eq!(
        out["first"],
        json!([
            {"seq":0,"kind":"command","server":null,"tool":null,"label":"echo calls-probe","status":"succeeded","exit_code":0,"line":"echo calls-probe","n":null,"timed":1,"dated":1},
            {"seq":1,"kind":"command","server":null,"tool":null,"label":"exit 3","status":"succeeded","exit_code":3,"line":"exit 3","n":null,"timed":1,"dated":1},
            {"seq":2,"kind":"call","server":"a","tool":"echo","label":"a.echo","status":"succeeded","exit_code":null,"line":null,"n":3,"timed":1,"dated":1}
        ]),
        "{out}"
    );
    assert_eq!(
        out["run"],
        json!([{"mine":1,"status":"running","calls":3,"dated":1}]),
        "{out}"
    );
    assert_eq!(
        out["later"],
        json!([{"seq":3,"label":"true","cut":1,"bounded":1}]),
        "a call made after the first look is indexed, its large input cut: {out}"
    );
    assert_eq!(
        out["names"],
        json!({"runs":true,"calls":true,"run_dirs":true}),
        "{out}"
    );
    assert_eq!(out["gone"], json!([{"calls":0,"runs":0}]), "{out}");
    rig.close().await;
}

// SQL over the session logs: the index holds pointers, the log holds the events.
// Two connections that start together index each line once; an appended line is
// picked up by the next run and a line still being written is not; the views and
// the full-text table answer; writes are refused; the databases of a mux and any
// other SQLite file attach read-only. The control is the vanished log: its rows go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sql_reads_session_logs_in_place_and_refuses_writes() {
    let rig = Rig::start().await;
    let first = rig
        .call(
            "python_execute",
            json!({"source":r#"
import sqlite3, threading
from concurrent.futures import ThreadPoolExecutor
# Keep the no-mux control independent of the host account event database.
os.environ.pop("BBOXY_RUN_DIR", None)
sessions = os.path.dirname(os.path.dirname(os.path.dirname(_launch["state"])))
def line(session, seq, event):
    return json.dumps({"v": {"major": 1, "minor": 3}, "session": session, "epoch": 1, "seq": seq,
                       "at": seq, "ts_ms": 1000 + seq, "cause": "C", "event": event}) + "\n"
with open(os.path.join(sessions, "SQLA.jsonl"), "w") as log:
    log.write(line("SQLA", 1, {"type": "session_started", "meta": {"session": "SQLA", "cwd": "/work", "profile": "codex",
                                "fork": ["PARENT", 4], "vcs": {"branch": "main"}}}))
    log.write(line("SQLA", 2, {"type": "turn_started", "turn": "T1"}))
    log.write(line("SQLA", 3, {"type": "item_started", "turn": "T1", "item": "I1", "kind": "tool_call"}))
    log.write("not json\n")
    log.write(line("SQLA", 4, {"type": "item_completed", "item": "I1", "status": {"status": "failed"},
                                "body": {"kind": "tool_call", "name": "Terminal", "input_raw": "make zebracrossing"}}))
    log.write(line("SQLA", 5, {"type": "item_started", "turn": "T1", "item": "I2", "kind": "native"}))
    log.write(line("SQLA", 6, {"type": "item_completed", "item": "I2", "status": {"status": "completed"},
                                "body": {"kind": "native", "raw": "zebracrossing frame"}}))
    log.write(line("SQLA", 7, {"type": "turn_ended", "turn": "T1", "reason": {"reason": "completed"},
                                "usage": {"input_tokens": 7, "output_tokens": 11, "cost_micros_usd": 5}}))
    log.write(line("SQLA", 8, {"type": "turn_started", "turn": "T2"})[:-7])
with open(os.path.join(sessions, "SQLB.jsonl"), "w") as log:
    log.write(line("SQLB", 1, {"type": "session_started", "meta": {"session": "SQLB", "cwd": "/gone", "profile": "claude"}}))

assert sql.acp_options("SQLB") is None
import tempfile
with tempfile.TemporaryDirectory(dir=sessions) as parent:
    folder=os.path.join(parent,"sessions")
    os.mkdir(folder)
    with open(os.path.join(folder,"ACP.jsonl"),"w") as log:
        log.write(line("ACP",1,{"type":"context_changed","config":{"acp_controls":{
            "requested":{"model":"beta"},"options":[{"category":"model","current":"alpha"}]}}}))
    state=Sql(folder,{},"ACP").acp_options()
    assert state["requested"]["model"]=="beta" and state["effective"]["model"]=="alpha"

start = threading.Barrier(2)
def index():
    start.wait(timeout=5)
    Sql(sessions, _launch["context"])._connect().close()
with ThreadPoolExecutor(max_workers=2) as pool:
    readers = [pool.submit(index) for _ in range(2)]
    for reader in readers:
        reader.result(timeout=15)

run = os.path.join(sessions, "mux")
for owner in ("seat-S", "swarm-W", "index-K", "account"):
    os.makedirs(os.path.join(run, owner))
bus = sqlite3.connect(os.path.join(run, "seat-S", "events.sqlite"))
bus.execute("create table events(seq integer, id text, ts integer, subject text, source text, payload blob)")
bus.execute("insert into events values(1, 'E1', 5, 'seat/S/state', 'adapter', ?)",
            (json.dumps({"seq": 1, "payload": {"state": "idle"}}).encode(),))
bus.commit(); bus.close()
fixture = os.path.join(run, "space #?.sqlite")
with sqlite3.connect(fixture) as other:
    other.execute('create table "a""b" (label text)')
    other.execute('insert into "a""b" values (?)', ("attached",))
    other.execute("create table events_fts_example (value text)")
other.close()
messages = sqlite3.connect(os.path.join(run, "swarm-W", "object.sqlite"))
messages.execute("create table msg_messages(seq integer, id text, sender text, request blob, envelope blob)")
messages.execute("insert into msg_messages values(1, 'M1', 'S', ?, ?)",
                 (json.dumps({"destination": "channels/test", "text": "hello"}),
                  json.dumps({"role": {"name": "solo"}})))
messages.execute("create table msg_deliveries(message, recipient, agent, evidence, held, attempt)")
messages.execute("insert into msg_deliveries values(1,'R','A','native-queued',null,null)")
messages.commit(); messages.close()
state = sqlite3.connect(os.path.join(run, "index-K", "object.sqlite"))
state.execute("create table kv(key text, value blob)")
state.execute("insert into kv values('doc/tasks/a.den', ?)", (json.dumps(
    {"id": "D1", "path": "tasks/a.den", "body": "do it",
     "metadata": {"type": "task", "status": "open", "title": "A", "assignee": "seat:S"}}).encode(),))
state.execute("insert into kv values('provenance/x', '{}')")
state.commit(); state.close()
os.environ["BBOXY_RUN_DIR"] = run
mux = Sql(sessions, {"seat_id": "S", "swarm_id": "W", "knowledge_binding": {"root_id": "K"}})
bus_rows = mux("select stream, subject, json_extract(payload, '$.state') state from bus")
docs = mux("select path, type, status, title, assignee, body from docs")
message_rows = mux("select id, sender, destination, role, text from messages")
assert mux("select assignee, verify, body from tasks")[0] == {"assignee":"seat:S", "verify":None, "body":"do it"}
assert mux("select evidence from deliveries join messages on message=id")[0].evidence == "native-queued"
assert [v.name for v in mux.tables("TASKS")] == ["tasks"]
assert not mux.tables("no_such_relation")
assert sql.tables("deliveries")[0].unavailable
names = {table.name for table in mux.tables() if "columns" in table}

def refused(query):
    try:
        sql(query)
    except sqlite3.Error as error:
        return str(error)
sql.attach("other", os.path.join(run, "seat-S", "events.sqlite"))
sql.attach("select", fixture)
{"log": sql("select seq, type, turn, item, kind, status, name from log where session = 'SQLA' order by seq"),
 "session": sql("select * from sessions where session = ?", "SQLA"),
 "turn": sql("select * from turns where session = :s", {"s": "SQLA"}),
 "items": sql("select turn, item, kind, name, status, started_ms, ended_ms, json_extract(body, '$.input_raw') input "
              "from items where session = 'SQLA' order by item"),
 "event": sql("select json_extract(event, '$.body.name') name from events where session = 'SQLA' and seq = 4"),
 "found": sql("select e.seq, snippet(events_fts, 0, '[', ']', '', 4) hit from events_fts "
              "join events e on e.id = events_fts.rowid where events_fts match 'zebracrossing'"),
 "copied": sql("select count(*) n from pragma_table_info('log') where name in ('event', 'line', 'body')")[0].n,
 "find": [[hit.session, hit.seq, hit.kind, hit.name, "[make zebracrossing]" in hit.hit]
          for hit in Sql(sessions, {}, "SQLA").find("make zebracrossing", mine=True)],
 "find_punctuation": [sql.find("zebra-crossing.py"), sql.find('a "quoted" word', kind="tool_call", session="SQLB")],
 "own": [sql.session, Sql(sessions, {}, "SQLA").session, Sql(sessions, {}, "absent").session],
 "hints": [refused("select e.rowid from events e"), refused("select 1 from events_fts where events_fts match 'zebra-crossing'"),
           refused("select nope from log")],
 "refused": [refused("delete from log"), refused("create table mine(a)"), refused("delete from other.events")],
 "query_guard": [refused("pragma query_only = off"), refused("detach database other")],
 "query_only": sql("pragma query_only")[0].query_only,
 "attached": sql("select subject from other.events")[0].subject,
 "catalogue_attached": {table.name: table.columns for table in sql.tables() if table.name.startswith("select.")},
 "attached_quoted": sql('select label from "select"."a""b"')[0].label,
 "bus": bus_rows, "docs": docs, "messages": message_rows,
 "views": sorted(names & {"bus", "docs", "messages", "events", "sessions", "turns", "items", "events_fts"}),
 "absent": sorted(sql.unavailable), "mux_absent": sorted(mux.unavailable),
 "catalogue": [table.columns for table in sql.tables() if table.name == "turns"]}
"#}),
        )
        .await;
    assert_eq!(first["status"], "completed", "{first}");
    let out = &first["result"];
    assert_eq!(
        out["log"],
        json!([
            {"seq":1,"type":"session_started","turn":null,"item":null,"kind":null,"status":null,"name":null},
            {"seq":2,"type":"turn_started","turn":"T1","item":null,"kind":null,"status":null,"name":null},
            {"seq":3,"type":"item_started","turn":"T1","item":"I1","kind":"tool_call","status":null,"name":null},
            {"seq":4,"type":"item_completed","turn":null,"item":"I1","kind":"tool_call","status":"failed","name":"Terminal"},
            {"seq":5,"type":"item_started","turn":"T1","item":"I2","kind":"native","status":null,"name":null},
            {"seq":6,"type":"item_completed","turn":null,"item":"I2","kind":"native","status":"completed","name":null},
            {"seq":7,"type":"turn_ended","turn":"T1","item":null,"kind":null,"status":null,"name":null}
        ]),
        "each complete line once, though two connections indexed together: {out}"
    );
    assert_eq!(
        out["session"],
        json!([{"session":"SQLA","started_ms":1001,"cwd":"/work","profile":"codex","harness":null,"forked_from":"PARENT","repo":null,"branch":"main","commit":null}])
    );
    assert_eq!(
        out["turn"],
        json!([{"session":"SQLA","turn":"T1","started_ms":1002,"ended_ms":1007,"reason":"completed","input_tokens":7,"output_tokens":11,"cached_input_tokens":null,"reasoning_tokens":null,"cost_micros_usd":5}])
    );
    assert_eq!(
        out["items"],
        json!([
            {"turn":"T1","item":"I1","kind":"tool_call","name":"Terminal","status":"failed","started_ms":1003,"ended_ms":1004,"input":"make zebracrossing"},
            {"turn":"T1","item":"I2","kind":"native","name":null,"status":"completed","started_ms":1005,"ended_ms":1006,"input":null}
        ])
    );
    assert_eq!(out["event"], json!([{"name":"Terminal"}]));
    // Provider frames stay queryable but out of the full-text index.
    assert_eq!(out["found"].as_array().unwrap().len(), 1, "{out}");
    assert_eq!(out["found"][0]["seq"], 4);
    assert!(
        out["found"][0]["hit"]
            .as_str()
            .unwrap()
            .contains("[zebracrossing]"),
        "{out}"
    );
    assert_eq!(out["copied"], 0, "the index stores no event text");
    // find() is the phrase search without the join or the quoting rules.
    assert_eq!(
        out["find"],
        json!([["SQLA", 4, "tool_call", "Terminal", true]]),
        "{out}"
    );
    assert_eq!(out["find_punctuation"], json!([[], []]), "{out}");
    assert_eq!(out["own"], json!([null, "SQLA", null]), "{out}");
    let hints = out["hints"].as_array().unwrap();
    assert!(
        hints[0]
            .as_str()
            .unwrap()
            .contains("events.id = events_fts.rowid"),
        "{out}"
    );
    assert!(
        hints[1].as_str().unwrap().contains("sql.find(text)"),
        "{out}"
    );
    assert_eq!(hints[2], "no such column: nope", "{out}");
    for refusal in out["refused"].as_array().unwrap() {
        assert!(
            refusal
                .as_str()
                .is_some_and(|text| text.contains("readonly")),
            "{out}"
        );
    }
    assert_eq!(
        out["query_guard"],
        json!(["not authorized", "not authorized"])
    );
    assert_eq!(out["query_only"], 1);
    assert_eq!(out["attached"], "seat/S/state");
    assert_eq!(out["attached_quoted"], "attached");
    assert_eq!(
        out["catalogue_attached"],
        json!({"select.a\"b": ["label"], "select.events_fts_example": ["value"]})
    );
    assert_eq!(
        out["messages"],
        json!([{"id":"M1","sender":"S","destination":"channels/test","role":"solo","text":"hello"}])
    );
    assert_eq!(
        out["bus"],
        json!([{"stream":"seat","subject":"seat/S/state","state":"idle"}])
    );
    assert_eq!(
        out["docs"],
        json!([{"path":"tasks/a.den","type":"task","status":"open","title":"A","assignee":"seat:S","body":"do it"}])
    );
    assert_eq!(
        out["views"],
        json!([
            "bus",
            "docs",
            "events",
            "events_fts",
            "items",
            "messages",
            "sessions",
            "turns"
        ])
    );
    assert_eq!(out["absent"], json!(["bus", "deliveries", "docs", "messages", "tasks"]));
    assert_eq!(out["mux_absent"], json!([]));
    assert_eq!(
        out["catalogue"][0],
        json!([
            "session",
            "turn",
            "started_ms",
            "ended_ms",
            "reason",
            "input_tokens",
            "output_tokens",
            "cached_input_tokens",
            "reasoning_tokens",
            "cost_micros_usd"
        ])
    );
    // The next run: the half-written line is now whole and one more follows;
    // the other log is gone.
    let second = rig
        .call(
            "python_execute",
            json!({"source":r#"
sessions = os.path.dirname(os.path.dirname(os.path.dirname(_launch["state"])))
with open(os.path.join(sessions, "SQLA.jsonl"), "a") as log:
    log.write('"T2"}}\n')
    log.write(json.dumps({"session": "SQLA", "seq": 9, "ts_ms": 1009, "event": {"type": "turn_queued", "turn": "T3"}}) + "\n")
os.remove(os.path.join(sessions, "SQLB.jsonl"))
{"rows": sql("select seq, type, turn from log where session = 'SQLA' and seq > 7 order by seq"),
 "total": sql("select count(*) n from log where session = 'SQLA'")[0].n,
 "gone": sql("select count(*) n from events where session = 'SQLB'")[0].n,
 "sessions": [row.session for row in sql("select session from sessions where session like 'SQL%'")]}
"#}),
        )
        .await;
    assert_eq!(second["status"], "completed", "{second}");
    assert_eq!(
        second["result"],
        json!({"rows":[{"seq":8,"type":"turn_started","turn":"T2"},{"seq":9,"type":"turn_queued","turn":"T3"}],
               "total":9,"gone":0,"sessions":["SQLA"]})
    );
    rig.close().await;
}

// `servitor` is the one Python name for the servitor toolkit: new writes the kit's files and
// never overwrites; build stores nothing when the compile fails. A scripted server stands in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn servitor_new_writes_a_kit_once_and_a_failed_build_stores_nothing() {
    let rig = Rig::start().await;
    let value = rig
        .call(
            "python_execute",
            json!({"source":r#"
import tempfile
class Fake:
    def __init__(self): self.calls = []
    def servitor_orient(self): return {"guide": "Servitors guide"}
    def servitor_new(self, name, kit):
        self.calls.append(("new", name, kit))
        return {"files": [{"path": f"{name}/Cargo.toml", "text": "not a manifest cargo accepts"},
                          {"path": f"{name}/src/lib.rs", "text": "// " + kit}]}
    def artifact_store(self, **arguments):
        self.calls.append(("store", arguments)); return {"id": "A", "revision": 1}
fake = Fake()
root = os.path.join(tempfile.mkdtemp(), "clock")
class Invalid:
    def servitor_new(self, name, kit):
        return {"files": [{"path": "clock/../outside", "text": "invalid"}]}
try:
    servitor.new("clock", path=root, server=Invalid())
except ValueError as error:
    assert "template path" in str(error) and not os.path.exists(root)
else:
    raise AssertionError("invalid kit path accepted")
made = servitor.new("clock", kit="sim", path=root, server=fake)
first = open(os.path.join(root, "src/lib.rs")).read()
try:
    servitor.new("clock", kit="game", path=root, server=fake); again = "overwrote"
except FileExistsError:
    again = "refused"
try:
    servitor.build(root, server=fake); built = "stored"
except (RuntimeError, ValueError) as error:
    built = str(error).splitlines()[0]
shutil.rmtree(os.path.dirname(root))
{"made": made == root, "first": first, "again": again, "kept": first == "// sim", "built": built,
 "calls": [c[0] for c in fake.calls], "guide": servitor.orient(server=fake)}
"#}),
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["result"];
    assert_eq!(out["made"], true);
    assert_eq!(out["again"], "refused");
    assert_eq!(out["kept"], true);
    assert_eq!(
        out["calls"],
        json!(["new", "new"]),
        "a failed build never reaches the store"
    );
    assert!(
        out["built"]
            .as_str()
            .unwrap()
            .contains("Cargo.toml has no package name"),
        "{out}"
    );
    assert_eq!(out["guide"], "Servitors guide");
    rig.close().await;
}

// The four invariants as checks over tool results, and the one close-out. Pure data
// in, findings out; a scripted server stands in for the mux. The control is the same
// stalled task with its owner alive: the finding must then be absent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swarm_audit_finds_each_broken_invariant_and_banish_names_every_step() {
    let rig = Rig::start().await;
    let value = rig
        .call(
            "python_execute",
            json!({"source":r#"
def seat(id, name, role, cls, lifecycle="open", process="running", tasks=()):
    return {"record": {"id": id, "name": name, "role": {"name": role, "class": cls},
                       "lifecycle": lifecycle, "generation": 1, "tasks": list(tasks)},
            "adapter": {"state": "idle"}, "process": {"state": process, "code": 0}}
def task(path, status, assignee=None, verified=True):
    meta = {"status": status}
    if assignee: meta["assignee"] = "seat:" + assignee
    if verified and status in ("reported", "accepted"): meta["verify_result"] = {"exit_code": 0}
    return {"path": path, "metadata": meta}
sound = swarm.audit(
    seats=[seat("O", "Oracle", "oracle", "oracle"), seat("E", "Exec", "executor", "worker", tasks=["t1"])],
    tasks=[task("tasks/a", "claimed", "E"), task("tasks/b", "done", "E"), task("tasks/c", "open")],
    workspaces={"workspaces": [], "unmanaged_worktrees": []}, free_gib=44)
broken = swarm.audit(
    seats=[seat("O", "Oracle", "oracle", "oracle", lifecycle="closed_retained"),
           seat("D", "Dead", "executor", "worker", process="exited", tasks=["t1"]),
           seat("I", "Idle", "executor", "worker"),
           seat("S", "Shell", "shell", "worker")],
    tasks=[task("tasks/stalled", "claimed", "D"), task("tasks/orphan", "running"),
           task("tasks/unproven", "reported", "I", verified=False)],
    workspaces={"workspaces": [{"workspace_id": "W", "task": "tasks/old", "task_status": "done",
                                "findings": ["release_due", "release_failed"], "error": "workspace_in_use"}],
                "unmanaged_worktrees": ["/tmp/stray"]}, free_gib=4.2)
control = swarm.audit(
    seats=[seat("O", "Oracle", "oracle", "oracle"), seat("D", "Alive", "executor", "worker", tasks=["t1"])],
    tasks=[task("tasks/stalled", "claimed", "D")],
    workspaces={"workspaces": [], "unmanaged_worktrees": []}, free_gib=44)
codes = sorted({f.code for f in broken.findings})
by_invariant = sorted({f.invariant for f in broken.findings})
stalled = [f for f in broken.findings if f.code == "task_owner_gone"][0]

class Fake:
    """The mux's tools, scripted: a reported task, its worker seat, one workspace."""
    def __init__(self, status="reported", accept=True, release=True, other_tasks=()):
        self.status, self.accept, self.release, self.other, self.calls = status, accept, release, list(other_tasks), []
    def task_status(self, task_path):
        return {"item": {"metadata": {"status": self.status, "assignee": "seat:E"}}}
    def task_accept(self, task_path):
        self.calls.append("accept")
        if not self.accept: raise RuntimeError("rejected: verify_result exit_code is 9; acceptance requires 0\n  hint")
        self.status = "accepted"; return {"task_status": "accepted"}
    def task_close(self, task_path):
        self.calls.append("close"); self.status = "done"; return {"task_status": "done"}
    def seat_get(self, seat_id):
        return {"record": {"lifecycle": "open", "generation": 3, "role": {"class": "worker"}, "tasks": self.other}}
    def seat_close(self, seat_id, expected_process_generation):
        self.calls.append(("seat_close", seat_id, expected_process_generation)); return {"status": "applied"}
    def workspace_audit(self, task_path):
        return {"workspaces": [{"workspace_id": "W", "revision": 7}]}
    def workspace_release(self, workspace_id, expected_revision):
        self.calls.append(("release", workspace_id, expected_revision))
        if not self.release: raise RuntimeError("workspace_in_use: an external process still has the checkout open")
        return {"workspace": {"state": "releasing"}}

clean = Fake(); done = swarm.banish("tasks/a", server=clean)
refused = Fake(accept=False); stopped = swarm.banish("tasks/a", server=refused)
held = Fake(status="done", release=False, other_tasks=["t2"]); partial = swarm.banish("tasks/a", server=held)
early = swarm.banish("tasks/a", server=Fake(status="claimed"))
{"sound": [sound.sound, sound.findings], "control": control.sound, "codes": codes, "invariants": by_invariant,
 "stalled": [stalled.subject, stalled.invariant, bool(stalled.repair)],
 "done": [done.banished, [s.step for s in done.steps], clean.calls],
 "stopped": [stopped.banished, stopped.steps, refused.calls],
 "partial": [partial.banished, [(s.step, s.ok, s.detail) for s in partial.steps]],
 "early": [early.banished, early.steps[0].detail]}
"#}),
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["result"];
    assert_eq!(out["sound"], json!([true, []]));
    assert_eq!(out["control"], true);
    assert_eq!(
        out["codes"],
        json!([
            "disk_below_allocation",
            "open_seat_process_exited",
            "report_without_verify_result",
            "seat_without_task",
            "swarm_without_oracle",
            "task_owner_gone",
            "task_without_owner",
            "unmanaged_worktree",
            "workspace_release_due",
            "workspace_release_failed"
        ])
    );
    assert_eq!(
        out["invariants"],
        json!([
            "every change traces upward",
            "every claim has a live owner",
            "everything that starts has an end",
            "no label is stronger than its evidence"
        ])
    );
    assert_eq!(
        out["stalled"],
        json!(["tasks/stalled", "every claim has a live owner", true])
    );
    assert_eq!(
        out["done"],
        json!([
            true,
            [
                "task_accept",
                "task_close",
                "seat_close",
                "workspace_audit",
                "workspace_release W"
            ],
            [
                "accept",
                "close",
                ["seat_close", "E", "3"],
                ["release", "W", 7]
            ]
        ])
    );
    // A refused acceptance is the first step's detail and nothing after it runs.
    assert_eq!(
        out["stopped"],
        json!([
            false,
            [{"step":"task_accept","ok":false,"detail":"rejected: verify_result exit_code is 9; acceptance requires 0"}],
            ["accept"]
        ])
    );
    // A seat with another task is kept, and a held workspace names what holds it.
    assert_eq!(
        out["partial"],
        json!([
            false,
            [
                ["seat_close", true, "kept: it holds another task"],
                ["workspace_audit", true, 1],
                [
                    "workspace_release W",
                    false,
                    "workspace_in_use: an external process still has the checkout open"
                ]
            ]
        ])
    );
    assert_eq!(
        out["early"],
        json!([
            false,
            "status is claimed; only a reported, accepted or done task can be banished"
        ])
    );
}

// A seat is refused the operator's unassigned inventory: the audit then reads
// the swarm's assigned tasks instead of failing. Broken control: a server that
// refuses every task_list still raises.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn swarm_audit_from_a_seat_reads_assigned_tasks_when_unassigned_is_refused() {
    let rig = Rig::start().await;
    let value = rig
        .call(
            "python_execute",
            json!({"source":r#"
class Seat:
    def __init__(self, refuse_all=False):
        self.refuse_all, self.calls = refuse_all, []
    def seat_list(self, **kw):
        return {"items": [{"record": {"id": "O", "name": "Solo", "role": {"name": "solo", "class": "oracle"},
                                      "lifecycle": "open", "generation": 1, "tasks": ["t1"]},
                           "adapter": {"state": "active"}, "process": {"state": "running", "code": 0}}]}
    def task_list(self, **kw):
        self.calls.append(sorted(kw))
        if kw.get("include_unassigned") or self.refuse_all:
            raise RuntimeError("rejected: unassigned task inventory requires the account operator")
        return {"items": [{"path": "tasks/a", "metadata": {"status": "claimed", "assignee": "seat:O"}}]}
    def workspace_audit(self):
        return {"workspaces": [], "unmanaged_worktrees": []}
seat = Seat(); report = swarm.audit(server=seat, free_gib=44)
try:
    swarm.audit(server=Seat(refuse_all=True), free_gib=44); control = "no error"
except RuntimeError as e:
    control = str(e)
{"sound": report.sound, "calls": seat.calls, "control": control}
"#}),
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["result"];
    assert_eq!(out["sound"], true, "{out}");
    assert_eq!(out["calls"], json!([["include_unassigned"], []]));
    assert_eq!(
        out["control"],
        "rejected: unassigned task inventory requires the account operator"
    );
}

// The formal loop returns data: a verdict is a value, a crash or a missing
// checker raises. A scripted `bboxy450-den` on PATH stands in for the checker.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn den_functions_return_parsed_verdicts_and_raise_on_crash_or_missing_checker() {
    let rig = Rig::start().await;
    let bin = rig._dir.path().join("bin");
    tokio::fs::create_dir(&bin).await.unwrap();
    let fake = bin.join("bboxy450-den");
    tokio::fs::write(
        &fake,
        r#"#!/bin/sh
case "$1 $2" in
"check --json")
    case "$3" in
    *bad.den)
        echo '{"path":"bad.den","report":{"records":[],"diagnostics":[{"code":"X101","line":3,"column":5,"record":"outbox","message":"state sent is unreachable","repair":"add a transition into sent"}]}}'
        exit 1 ;;
    *crash.den) echo "crash.den: No such file or directory (os error 2)" >&2; exit 2 ;;
    *)
        echo '{"path":"specs/a.den","report":{"records":[{"kind":"machine","name":"outbox","intent":"deliver once","domains":[],"states":3,"transitions":4,"invariants":[],"assumptions":[],"properties":[],"theorems":["once"],"scenarios":1}],"diagnostics":[]}}'
        echo '{"path":"specs/b.den","report":{"records":[{"kind":"machine","name":"inbox","intent":"","domains":[],"states":1,"transitions":0,"invariants":[],"assumptions":[],"properties":[],"theorems":[],"scenarios":0}],"diagnostics":[]}}' ;;
    esac ;;
"next specs/a.den") echo '{"choices":[{"outcome":"accepted"}]}' ;;
"next bad.den") echo "trace mismatch" >&2; exit 1 ;;
"graph root.den")
    [ "$3 $4 $5 $6 $7 $8" = "--bind sql:rows my file --choose which run sql:rows" ] || exit 2
    echo '{"root":"root.den"}' ;;
"lean --out")
    : > "$3/Outbox.lean"; : > "$3/OutboxCheck.lean"; : > "$3/OutboxProof.lean"; : > "$3/Other.lean"
    echo "$4 -> $3/Outbox"
    echo "specs/b.den:1:1 X905 theorems once have no proof. Repair: write specs/b.lean -> proving once"
    exit 1 ;;
"replay "*)
    shift
    [ "$#" = 3 ] || { echo "usage" >&2; exit 2; }
    echo "$2:"
    echo "$3:4:1 X700 step deliver is not allowed from sent. Repair: record the retry first"
    exit 1 ;;
"render --markdown")
    [ "$3" = "--out" ] || { echo "usage" >&2; exit 2; }
    echo "$4/specs/a.md <- Outbox 0123456789ab"
    echo "$4/specs/b.md unchanged" ;;
*) echo "usage: bboxy450-den check [--json] PATH..." >&2; exit 2 ;;
esac
"#,
    )
    .await
    .unwrap();
    tokio::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755))
        .await
        .unwrap();
    let value = rig
        .call(
            "python_execute",
            json!({"inputs":{"bin":bin},"source":r#"
import os, contextlib, io
path = os.environ["PATH"]
os.environ["PATH"] = inputs.bin + os.pathsep + path
def raised(action):
    try:
        action()
    except RuntimeError as error:
        return str(error)
os.mkdir("lean")
printed = io.StringIO()
with contextlib.redirect_stdout(printed):
    class Provider:
        def knowledge_fetch(self, locator, **args):
            assert locator == "tasks/slug/bla.den"
            if args.get("compile"):
                return _ready(dict(etag="v1", body="exercise", frontmatter=dict(type="task", verify="check"),
                    graph=dict(nodes=[dict(id="spec",kind="machine",next=dict(choices=[
                       dict(call="go",outcome="accepted"),dict(call="stop",outcome="ignored")]))])))
            if args.get("body_offset"):
                assert args["etag"] == "v1"
                return _ready(dict(frontmatter=dict(type="task"),body="b",body_truncated=True,next=None,truncated=False))
            return _ready(dict(frontmatter=dict(type="task"),body="a",body_truncated=True,next=1,etag="v1"))
    saved = kb.__globals__["bboxy"]
    try:
        kb.__globals__["bboxy"] = Provider()
        decision = tasks("slug/bla.den").next
        assert decision.verify == "check" and [a.call for a in decision.actions] == ["go"]
        assert den.compile("tasks/slug/bla.den").etag == "v1"
        assert tasks("tasks/slug/bla.den").body == "ab"
    finally:
        kb.__globals__["bboxy"] = saved
    assert den.next("specs/a.den").choices[0].outcome == "accepted"
    assert den.graph("root.den", bind={"sql:rows":"my file"}, choices={"which run":"sql:rows"}).root == "root.den"
    try:
        den.next("bad.den")
        assert False
    except ValueError as error:
        assert str(error) == "trace mismatch"
    sound = den.check("specs")
    unsound = den.check("specs/bad.den")
    lean = den.lean("specs/a.den", out="lean")
    replay = den.replay("specs/a.den", "one.trace", "two.trace")
    render = den.render("specs", "docs")
    crash = raised(lambda: den.check("specs/crash.den"))
os.environ["PATH"] = os.path.join(inputs.bin, "empty")
missing = raised(lambda: den.check("specs"))
{"sound": [sound.sound, [r.name for r in sound.records], sound.diagnostics],
 "unsound": unsound, "lean": lean,
 "replay": replay, "render": render, "crash": crash, "missing": missing, "printed": printed.getvalue()}
"#}),
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["result"];
    assert_eq!(out["sound"], json!([true, ["outbox", "inbox"], []]));
    assert_eq!(
        out["unsound"],
        json!({"sound":false,"records":[],"diagnostics":[{"path":"bad.den","code":"X101","line":3,"column":5,"record":"outbox","message":"state sent is unreachable","repair":"add a transition into sent"}]})
    );
    assert_eq!(
        out["lean"],
        json!({"sound":false,"out":"lean","files":["lean/Outbox.lean","lean/OutboxCheck.lean","lean/OutboxProof.lean"],
            "lines":["specs/b.den:1:1 X905 theorems once have no proof. Repair: write specs/b.lean -> proving once"]})
    );
    assert_eq!(
        out["replay"],
        json!({"conforms":false,"lines":["one.trace:","two.trace:4:1 X700 step deliver is not allowed from sent. Repair: record the retry first"]})
    );
    assert_eq!(
        out["render"],
        json!({"sound":true,"files":["docs/specs/a.md","docs/specs/b.md"],"lines":[]})
    );
    assert_eq!(
        out["crash"],
        "bboxy450-den check exited 2\ncrash.den: No such file or directory (os error 2)"
    );
    assert!(
        out["missing"]
            .as_str()
            .unwrap()
            .starts_with("bboxy450-den is not available"),
        "{out}"
    );
    assert_eq!(
        out["printed"], "",
        "the functions return data and print nothing"
    );
    assert_eq!(
        value["calls"], 9,
        "each ran through the command path: {value}"
    );
    rig.close().await;
}

// The failures agents hit most in real sessions (2026-11-18 logs), each the
// runtime contradicting its own description: `tools.search` without `await`
// returned a coroutine; `store` refused path keys and had no setdefault;
// `commands.run` results had no `.code`/`.out`; a `bboxy.*` result could not be
// passed to `asyncio.gather`; `fs` had no `read`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_runtime_reads_the_way_its_description_says() {
    let rig = Rig::start().await;
    let value = rig
        .run(
            r#"
import asyncio
found = tools.search('echo', limit=2)
listed = tools.a.tools()
described = tools.a.describe('echo')
servers = tools.servers()
store["specs/cloud-atc"] = {"rev": 1}
store.setdefault("tasks/harmony-1", [])
store.update({"plain": 2})
popped = store.pop("plain")
run = await commands.run(["/bin/sh", "-c", "echo hi; exit 3"])
gathered = await asyncio.gather(tools.a.echo(op_id=1), tools.a.echo(op_id=2))
fs.write("note.txt", "body")
{"found": [[t.server, t.name] for t in found], "awaited": [t.name for t in await tools.search('echo', limit=1)],
 "listed": len(listed) > 0, "described": described.signature.startswith("echo("),
 "servers": len(servers) > 0,
 "keys": store.keys(), "items": dict(store.items())["specs/cloud-atc"], "popped": popped,
 "run": [run.code, run.ok, run.out, run.err],
 "gathered": [g.arguments.op_id for g in gathered], "read": fs.read("note.txt")}
"#,
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["emitted"][0];
    assert_eq!(out["found"], json!([["a", "echo"], ["z", "echo"]]), "{out}");
    assert_eq!(out["awaited"], json!(["echo"]));
    assert_eq!(out["listed"], true);
    assert_eq!(out["described"], true);
    assert_eq!(out["servers"], true);
    assert_eq!(out["keys"], json!(["specs/cloud-atc", "tasks/harmony-1"]));
    assert_eq!(out["items"], json!({"rev": 1}));
    assert_eq!(out["popped"], 2);
    assert_eq!(out["run"], json!([3, false, "hi\n", ""]));
    assert_eq!(out["gathered"], json!([1, 2]));
    assert_eq!(out["read"], "body");
    rig.close().await;
}

// keeps: specs/python-charts — nested writes bind exact admitted source, and
// an ordinary stdout line is independent of the typed display result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn artifact_broker_binds_proxy_calls_and_round_trips_typed_display() {
    let rig = Rig::start_managed(true).await;
    let source = r#"
first = tools.native.artifact_store(content="α")
second = await mcp.call("native", "artifact_update", {"id": first.id, "expected_revision": 1, "content": "β"})
print(first.reference)
display(second.data)
"#;
    let record = rig.run(source).await;
    assert_eq!(record["status"], "completed", "{record}");
    assert_eq!(
        record["displayed"],
        json!(["![[artifact:0000000000000000000000000A]]"])
    );
    assert_eq!(record["emitted"], json!([]));
    let printed = record["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|chunk| chunk["text"].as_str())
        .collect::<String>();
    assert_eq!(printed, "![[artifact:0000000000000000000000000A]]\n");
    for name in ["artifact_store", "artifact_update"] {
        let bytes = tokio::fs::read(rig._dir.path().join(format!("{name}.source.json")))
            .await
            .unwrap();
        let retained: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(retained["execution_id"], record["execution_id"]);
        assert_eq!(retained["source"], source);
    }
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn visual_result_uses_image_receipt_without_display_or_stdout() {
    let rig = Rig::start_managed(true).await;
    let record = rig.run("saved = tools.native.artifact_store(content='α')\nprint('![[artifact:0000000000000000000000000B]]')\nraise ValueError('later failure')").await;
    assert_eq!(record["status"], "failed");
    assert_eq!(
        record["displayed"],
        json!(["![[artifact:0000000000000000000000000A]]"])
    );
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn artifact_display_retries_only_definite_nonadmission() {
    let rig = Rig::start_managed(true).await;
    let source = r#"
attempts = []
def occupied(**args):
    attempts.append(args)
    if len(attempts) == 1:
        raise ToolError({"structuredContent":{"status":"rejected","error":{"code":"provider_busy"}}})
    return "saved"
saved = _write_artifact(occupied, content="same bytes")
refusals = []
for status, code in [("unknown", "provider_busy"), ("rejected", "artifact_conflict")]:
    def failed(**args):
        refusals.append(args)
        raise ToolError({"structuredContent":{"status":status,"error":{"code":code}}})
    try:
        _write_artifact(failed, content="no redispatch")
    except ToolError as error:
        assert error.code == code
emit({"saved":saved,"attempts":attempts,"refusals":refusals})
"#;
    let record = rig.run(source).await;
    assert_eq!(record["status"], "completed", "{record}");
    assert_eq!(
        record["emitted"],
        json!([{"saved":"saved",
                "attempts":[{"content":"same bytes"},{"content":"same bytes"}],
                "refusals":[{"content":"no redispatch"},{"content":"no redispatch"}]}])
    );
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_python_wakes_report_progress_without_consuming_completion() {
    assert_eq!(DEFAULT_TIMEOUT, 36_000_000);
    assert_eq!(PROGRESS_INTERVAL, Duration::from_secs(1800));
    let (wake, mut inbox) = mpsc::channel(1);
    let rig = Rig::start_with_completion(
        tempfile::tempdir().unwrap(),
        SessionId::new(),
        true,
        Some(wake),
    )
    .await;
    let handle = rig
        .call(
            "python_execute",
            json!({"source":"import time; time.sleep(60)", "wait_ms":0}),
        )
        .await;
    assert_eq!(handle["completion_wake"], "pending");
    let id = handle["execution_id"].as_str().unwrap().parse().unwrap();
    let run = rig.service.0.runs.lock().await[&id].clone();
    let service = rig.service.clone();
    let progress = tokio::spawn(async move {
        service
            .progress_wakes(&run, Duration::from_millis(20))
            .await
    });
    let mut previous = None;
    for _ in 0..2 {
        let wake = tokio::time::timeout(Duration::from_secs(3), inbox.recv())
            .await
            .unwrap()
            .unwrap();
        let wake = wake.admit(&[]).await.unwrap();
        assert_ne!(wake.turn.0, id);
        assert_ne!(Some(wake.turn), previous);
        previous = Some(wake.turn);
        let [crate::protocol::InputBlock::Text { text }] = wake.blocks.as_slice() else {
            panic!("one progress message")
        };
        assert!(text.contains(&id.to_string()) && text.contains("still running"));
        wake.settled.send(true).unwrap();
    }
    let stale = tokio::time::timeout(Duration::from_secs(3), inbox.recv())
        .await
        .unwrap()
        .unwrap();
    progress.abort();
    assert!(progress.await.unwrap_err().is_cancelled());
    assert!(stale.admit(&[]).await.is_none());
    rig.call("python_execution_cancel", json!({"execution_id":id}))
        .await;
    let terminal = tokio::time::timeout(Duration::from_secs(5), inbox.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(terminal.turn.0, id);
    terminal.settled.send(true).unwrap();
    rig.close().await;
}

// Every wake resumes work, so every wake carries the seat's reminder (focus and
// attention), read from the seat when the wake is sent: a run that finished,
// failed or was cancelled before its worker could say anything carries it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_completion_wake_carries_the_seats_reminder() {
    let (wake, mut inbox) = mpsc::channel(1);
    let rig = Rig::start_with_completion(
        tempfile::tempdir().unwrap(),
        SessionId::new(),
        true,
        Some(wake),
    )
    .await;
    let set = rig
        .run("tools.native.attention_set(focus='ship the release')")
        .await;
    assert_eq!(set["status"], "completed", "{set}");
    for (source, cancel, status) in [
        ("import time; time.sleep(1)", false, "completed"),
        ("1/0", false, "failed"),
        ("import time; time.sleep(60)", true, "cancelled"),
    ] {
        let handle = rig
            .call("python_execute", json!({"source":source, "wait_ms":0}))
            .await;
        assert_eq!(handle["completion_wake"], "pending", "{handle}");
        if cancel {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let stop = rig
                .call(
                    "python_execution_cancel",
                    json!({"execution_id":handle["execution_id"]}),
                )
                .await;
            assert!(stop["cancel_requested"] == true, "{stop}");
        }
        let done = tokio::time::timeout(Duration::from_secs(20), inbox.recv())
            .await
            .unwrap()
            .unwrap();
        let done = done.admit(&[]).await.expect("admitted");
        let [crate::protocol::InputBlock::Text { text }] = done.blocks.as_slice() else {
            panic!("one completion message")
        };
        let (brief, wake) = text.split_once("</seat-attention>\n\n").unwrap();
        let record: Value = serde_json::from_str(wake.rsplit_once('\n').unwrap().1).unwrap();
        assert_eq!(record["status"], status, "{text}");
        assert!(
            record.get("reminder").is_none(),
            "words first, not data: {text}"
        );
        assert_eq!(
            brief, "<seat-attention>Focus: \"ship the release\". 1 live task, nothing due.",
            "{text}"
        );
        done.settled.send(true).unwrap();
    }
    rig.close().await;
}

// A wake waits in the actor's queue while a turn runs; its reminder is what the
// seat holds when the actor admits it, not when the run finished. A task index
// that is settling is asked again rather than reported as no tasks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_wake_carries_the_reminder_at_admission() {
    let (wake, mut inbox) = mpsc::channel(1);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    let rig = Rig::start_with_completion(dir, SessionId::new(), true, Some(wake)).await;
    let set = rig.run("tools.native.attention_set(focus='A')").await;
    assert_eq!(set["status"], "completed", "{set}");
    let handle = rig
        .call("python_execute", json!({"source":"1", "wait_ms":0}))
        .await;
    assert_eq!(handle["completion_wake"], "pending", "{handle}");
    let queued = tokio::time::timeout(Duration::from_secs(20), inbox.recv())
        .await
        .unwrap()
        .unwrap();
    // The busy turn changes focus, and the index is mid-settle at admission.
    let set = rig.run("tools.native.attention_set(focus='B')").await;
    assert_eq!(set["status"], "completed", "{set}");
    std::fs::write(root.join("attention-settling"), "2").unwrap();
    let done = queued.admit(&[]).await.expect("admitted");
    let [crate::protocol::InputBlock::Text { text }] = done.blocks.as_slice() else {
        panic!("one completion message")
    };
    assert!(
        text.starts_with(
            "<seat-attention>Focus: \"B\". 1 live task, nothing due.</seat-attention>\n\n"
        ),
        "{text}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("attention-settling")).unwrap(),
        "0"
    );
    // An index that never settles is passed on as read, not as "no tasks".
    std::fs::write(root.join("attention-settling"), "1000").unwrap();
    let handle = rig
        .call("python_execute", json!({"source":"2", "wait_ms":0}))
        .await;
    assert_eq!(handle["completion_wake"], "pending", "{handle}");
    let queued = inbox.recv().await.unwrap();
    let done = queued.admit(&[]).await.expect("admitted");
    let [crate::protocol::InputBlock::Text { text }] = done.blocks.as_slice() else {
        panic!("one completion message")
    };
    assert!(
        text.starts_with("<seat-attention>Focus: \"B\". Your tasks could not be read (settling)"),
        "{text}"
    );
    done.settled.send(true).unwrap();
    rig.close().await;
}

// A background run's own result reads the seat's brief a moment before its
// completion wake. The result asks as a result, so the wake still says the
// brief; the next wake, with nothing changed, is the message alone, and a
// focus change is said again (observed silent on 0.3.14, 2026-12-19).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runs_own_result_does_not_silence_its_completion_wake() {
    let (wake, mut inbox) = mpsc::channel(1);
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    let rig = Rig::start_with_completion(dir, SessionId::new(), true, Some(wake)).await;
    std::fs::write(root.join("attention-ledger"), "{}").unwrap();
    let set = rig.run("tools.native.attention_set(focus='A')").await;
    assert_eq!(set["status"], "completed", "{set}");
    let mut wake_text = async |source: &str| {
        let handle = rig
            .call("python_execute", json!({"source":source, "wait_ms":0}))
            .await;
        assert_eq!(handle["completion_wake"], "pending", "{handle}");
        let queued = tokio::time::timeout(Duration::from_secs(20), inbox.recv())
            .await
            .unwrap()
            .unwrap();
        let done = queued.admit(&[]).await.expect("admitted");
        let [crate::protocol::InputBlock::Text { text }] = done.blocks.as_slice() else {
            panic!("one completion message")
        };
        let text = text.clone();
        done.settled.send(true).unwrap();
        text
    };
    // The rig's seat server is `native`, so the run reads as its result would
    // (worker.py `_remind` asks the seat with `result: true`).
    let as_result = "tools.native.attention_get(result=True)";
    let first = wake_text(as_result).await;
    assert!(
        first.starts_with("<seat-attention>Focus: \"A\". 1 live task, nothing due.</seat-attention>\n\nPython execution completion."),
        "{first}"
    );
    let said: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("attention-ledger")).unwrap())
            .unwrap();
    assert!(
        said["result"].is_string() && said["wake"].is_string(),
        "both channels asked: {said}"
    );
    let second = wake_text(as_result).await;
    assert!(
        second.starts_with("Python execution completion."),
        "unchanged: {second}"
    );
    let third = wake_text(&format!(
        "tools.native.attention_set(focus='B'); {as_result}"
    ))
    .await;
    assert!(
        third.starts_with("<seat-attention>Focus: \"B\"."),
        "a change is said: {third}"
    );
    // Broken control: a result that asks as a wake (0.3.14) silences its wake.
    let broken =
        wake_text("tools.native.attention_set(focus='C'); tools.native.attention_get(wake=True)")
            .await;
    assert!(
        broken.starts_with("Python execution completion."),
        "the control must be silent: {broken}"
    );
    rig.close().await;
}

// The seat's brief goes first, in words, and the process data stays as it was.
// A seat that sends no brief (an older term) still gets the reminder record.
#[test]
fn stamp_puts_the_seats_brief_first() {
    let brief = "<seat-attention>Focus: \"f\". 1 live task, nothing due.</seat-attention>";
    let r = json!({"focus":"f","attention":{"tasks":["T"],"rules":0,"muted":false},"due":[],"brief":brief});
    let wake = "Python execution completion.\n{\"status\":\"completed\"}";
    assert_eq!(wake::stamp(wake, r), format!("{brief}\n\n{wake}"));
    // The seat heard this already (term attention::gate): the wake is the message alone.
    let heard = json!({"focus":"f","attention":{"tasks":["T"],"rules":0,"muted":false},"due":[],"brief":null});
    assert_eq!(wake::stamp(wake, heard), wake);
    let legacy = json!({"focus":"f","attention":{"tasks":[],"rules":0,"muted":false}});
    let plain = wake::stamp(
        "Python execution X is still running after 30 minutes.",
        legacy.clone(),
    );
    let (head, tail) = plain.rsplit_once('\n').unwrap();
    assert_eq!(
        head,
        "Python execution X is still running after 30 minutes."
    );
    assert_eq!(
        serde_json::from_str::<Value>(tail).unwrap(),
        json!({"reminder": legacy})
    );
    let record = wake::stamp(wake, legacy.clone());
    let (_, tail) = record.rsplit_once('\n').unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(tail).unwrap(),
        json!({"status":"completed","reminder": legacy})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn python_run_completion_wakes_recovered_loss_once() {
    let (wake, mut inbox) = mpsc::channel(1);
    let rig = Rig::start_with_completion(
        tempfile::tempdir().unwrap(),
        SessionId::new(),
        true,
        Some(wake),
    )
    .await;
    let value = rig
        .call(
            "python_execute",
            json!({"source":"print('synchronous result')"}),
        )
        .await;
    assert_eq!(value["status"], "completed");
    assert!(value["completion_wake"].is_null());
    assert!(inbox.try_recv().is_err());
    let id = value["execution_id"].as_str().unwrap().parse().unwrap();
    let mut record = rig.service.get_record(id).await.unwrap();
    // Simulate restart from the last checkpoint while the process was active.
    record.status = "running".into();
    record.exit_code = None;
    record.wake_pending = true;
    rig.service.0.runs.lock().await.remove(&id);
    rig.service.save_record(&record).await.unwrap();

    let [lost] = rig
        .service
        .recover()
        .await
        .unwrap()
        .try_into()
        .unwrap_or_else(|_| panic!("one lost run"));
    assert_eq!(lost.status, "unknown");
    let service = rig.service.clone();
    let recover = tokio::spawn(async move { service.wake_completion(&lost).await });
    let wake = tokio::time::timeout(Duration::from_secs(3), inbox.recv())
        .await
        .unwrap()
        .unwrap();
    let wake = wake.admit(&[]).await.expect("same seat after recovery");
    let [crate::protocol::InputBlock::Text { text }] = wake.blocks.as_slice() else {
        panic!("one wake input")
    };
    // The record is the wake's last line, after the seat's brief and the header.
    let result: Value = serde_json::from_str(text.rsplit_once('\n').unwrap().1).unwrap();
    assert_eq!(wake.turn.0, id);
    assert_eq!(result["status"], "lost");
    assert_eq!(result["error"], "execution_interrupted");
    assert!(result["exit_code"].is_null());
    wake.settled.send(true).unwrap();
    recover.await.unwrap();
    assert!(rig.service.recover().await.unwrap().is_empty());
    assert!(inbox.try_recv().is_err());
    rig.close().await;
}

// `ios` is a program over three command-line tools. Scripted `xcrun`, `baguette`
// and `maestro` stand in for them and log every call, so the test checks the
// exact commands, the rows, both refusals of an unclear tap, a failing flow as a
// value, and the control: with the tools gone, the error names the install.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ios_drives_one_named_simulator_through_scripted_tools() {
    let rig = Rig::start().await;
    let bin = rig._dir.path().join("bin");
    tokio::fs::create_dir(&bin).await.unwrap();
    let tools = [
        (
            "xcrun",
            r#"#!/bin/sh
D=$(dirname "$0"); echo "xcrun $*" >> "$D/log"
state() { printf '{"devices":{"com.apple.CoreSimulator.SimRuntime.iOS-27-0":[{"name":"bboxy-main","udid":"U-1","state":"%s","isAvailable":true},{"name":"iPhone 18 Pro","udid":"U-9","state":"Booted","isAvailable":true}]}}' "$1" > "$D/devices.json"; }
case "$1 $2 $3 $4" in
"simctl list -j devices") cat "$D/devices.json" 2>/dev/null || echo '{"devices":{}}' ;;
"simctl list -j runtimes") echo '{"runtimes":[{"identifier":"R-26-3","version":"26.3.1","platform":"iOS","isAvailable":true},{"identifier":"R-27-0","version":"27.0","platform":"iOS","isAvailable":true},{"identifier":"R-27-1","version":"27.1","platform":"iOS","isAvailable":false},{"identifier":"W-28","version":"28.0","platform":"watchOS","isAvailable":true}]}' ;;
"simctl create "*) state Shutdown; echo U-1 ;;
"simctl shutdown "*) state Shutdown ;;
"simctl delete "*) rm "$D/devices.json" ;;
"xcodebuild -project "*)
    while [ "$1" != "-derivedDataPath" ]; do shift; done
    [ -e "$D/broken" ] && { echo "/src/A.swift:3:1: error: cannot find 'x' in scope"; echo "** BUILD FAILED **"; exit 65; }
    app="$2/Build/Products/Debug-iphonesimulator/App.app"; mkdir -p "$app"
    printf '<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>CFBundleIdentifier</key><string>com.example.app</string></dict></plist>' > "$app/Info.plist" ;;
esac
"#,
        ),
        (
            "baguette",
            r#"#!/bin/sh
D=$(dirname "$0"); echo "baguette $*" >> "$D/log"
case "$1" in
boot) sed -i '' 's/"state":"Shutdown","isAvailable":true},{"name":"iPhone/"state":"Booted","isAvailable":true},{"name":"iPhone/' "$D/devices.json" ;;
describe-ui) echo '{"role":"AXApplication","label":"App","identifier":null,"value":null,"enabled":true,"hidden":false,"frame":{"x":0,"y":0,"width":390,"height":844},"screen":{"width":390,"height":844},"children":[{"role":"AXButton","label":"Save","identifier":"save-id","value":null,"enabled":true,"hidden":false,"frame":{"x":10,"y":20,"width":100,"height":40},"children":[{"role":"AXStaticText","label":"Item one","identifier":null,"value":"1","enabled":false,"hidden":false,"frame":{"x":0,"y":100,"width":50,"height":20},"children":[]}]},{"role":"AXStaticText","label":"Item two","identifier":null,"value":null,"enabled":true,"hidden":false,"frame":{"x":0,"y":200,"width":50,"height":20},"children":[]},{"role":"AXButton","label":"Ghost","identifier":null,"value":null,"enabled":true,"hidden":true,"frame":{"x":0,"y":0,"width":9,"height":9},"children":[]},{"role":"AXGroup","label":null,"identifier":null,"value":null,"enabled":true,"hidden":false,"frame":{"x":0,"y":0,"width":9,"height":9},"children":[]}]}' ;;
serve) echo "address already in use" >&2; exit 1 ;;
esac
"#,
        ),
        (
            "maestro",
            r#"#!/bin/sh
D=$(dirname "$0"); echo "maestro $*" >> "$D/log"
while [ "$1" != "--output" ]; do shift; done
echo '<testsuites><testsuite><testcase name="opens" time="1.5"/><testcase name="saves" time="2"><failure message="No visible element found: Saved"/></testcase></testsuite></testsuites>' > "$2"
echo "1/2 Flows Failed"; exit 1
"#,
        ),
    ];
    for (name, script) in tools {
        let path = bin.join(name);
        tokio::fs::write(&path, script).await.unwrap();
        tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .await
            .unwrap();
    }
    let value = rig
        .call(
            "python_execute",
            json!({"inputs":{"bin":bin},"source":r#"
import os, socket
path = os.environ["PATH"]
os.environ["PATH"] = inputs.bin + os.pathsep + path
ios.CACHE = os.path.join(inputs.bin, "cache"); ios.SERVE_WAIT = 10
def raised(action):
    try:
        action()
    except RuntimeError as error:
        return str(error)
class Fake:
    def __init__(self):
        self.calls = []
    def browser_pane(self, url):
        return {"pane": "P"}
    def browser_cdp(self, pane, method, params):
        self.calls.append([pane, method, "'asc.simFormat', 'mjpeg'" in params["expression"]])
before = list(ios.devices())
early = raised(lambda: ios.screen())
up = ios.up()
again = ios.up()
built = ios.build(os.path.join(inputs.bin, "App.xcodeproj"), "App")
open(os.path.join(inputs.bin, "broken"), "w").close()
broken = raised(lambda: ios.build(os.path.join(inputs.bin, "App.xcodeproj"), "App"))
ios.install(built.app); ios.launch(built.bundle, "-fixture", "a")
rows = ios.screen()
ios.tap("Save"); ios.tap("save-id"); ios.tap(rows[0]); ios.tap((5, 6))
ambiguous = raised(lambda: ios.tap("Item")); absent = raised(lambda: ios.tap("Nope"))
ios.type("abc"); ios.type("héllo"); ios.press(); ios.swipe("Item two", (10, 20))
shot = ios.shot(os.path.join(inputs.bin, "s.png"))
flow = ios.flow(os.path.join(inputs.bin, "f.yaml"), env={"K": "v"})
listener = socket.socket(); listener.bind(("127.0.0.1", 0)); listener.listen()
browser = Fake()
pane = ios.pane(port=listener.getsockname()[1], server=browser)
port = listener.getsockname()[1]; listener.close()
dead = raised(lambda: ios.pane(port=port, server=Fake()))
recorded = os.listdir(ios.CACHE)
down = ios.down(delete=True)
after = list(ios.devices())
log = [line.replace(inputs.bin, "BIN").replace(str(port) if line.startswith("baguette serve") else "\0", "PORT")
       for line in open(os.path.join(inputs.bin, "log")).read().splitlines() if " list -j " not in line]
os.environ["PATH"] = os.path.join(inputs.bin, "empty")
gone = raised(lambda: ios.devices())
os.environ["PATH"] = path
{"before": before, "early": early, "up": [up, again], "built": [built.app.replace(inputs.bin, "BIN"), built.bundle],
 "broken": broken, "rows": rows, "ambiguous": ambiguous, "absent": absent,
 "shot": shot.replace(inputs.bin, "BIN"), "flow": [flow.passed, flow.tests, flow.lines],
 "pane": [pane.url.replace(str(port), "PORT"), pane.pane, browser.calls], "dead": dead.replace(str(port), "PORT"),
 "recorded": sorted(f.replace(str(port), "PORT") for f in recorded), "left": sorted(f.replace(str(port), "PORT") for f in os.listdir(ios.CACHE)),
 "down": down, "after": after, "log": log, "gone": gone}
"#}),
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["result"];
    assert_eq!(out["before"], json!([]));
    assert_eq!(
        out["early"],
        "there is no simulator main: call ios.up('main')"
    );
    let booted = json!({"name":"main","udid":"U-1","state":"Booted","runtime":"iOS-27-0"});
    assert_eq!(out["up"], json!([booted, booted]));
    assert_eq!(
        out["built"],
        json!([
            "BIN/cache/App/Build/Products/Debug-iphonesimulator/App.app",
            "com.example.app"
        ])
    );
    assert_eq!(
        out["broken"],
        "xcodebuild App exited 65\n/src/A.swift:3:1: error: cannot find 'x' in scope"
    );
    // Hidden and unnamed nodes are not rows; x and y are the centre.
    assert_eq!(
        out["rows"],
        json!([
            {"role":"Application","label":"App","id":"","value":"","enabled":true,"x":195,"y":422,"w":390,"h":844},
            {"role":"Button","label":"Save","id":"save-id","value":"","enabled":true,"x":60,"y":40,"w":100,"h":40},
            {"role":"StaticText","label":"Item one","id":"","value":"1","enabled":false,"x":25,"y":110,"w":50,"h":20},
            {"role":"StaticText","label":"Item two","id":"","value":"","enabled":true,"x":25,"y":210,"w":50,"h":20}
        ])
    );
    assert_eq!(
        out["ambiguous"],
        "2 elements match 'Item'; on screen: Item one, Item two"
    );
    assert_eq!(
        out["absent"],
        "0 elements match 'Nope'; on screen: App, Item one, Item two, Save"
    );
    assert_eq!(out["shot"], "BIN/s.png");
    assert_eq!(
        out["flow"],
        json!([
            false,
            [
                {"name":"opens","passed":true,"seconds":1.5,"failure":null},
                {"name":"saves","passed":false,"seconds":2.0,"failure":"No visible element found: Saved"}
            ],
            ["1/2 Flows Failed"]
        ])
    );
    assert_eq!(
        out["pane"],
        json!([
            "http://127.0.0.1:PORT/simulators/U-1",
            "P",
            [["P", "Runtime.evaluate", true]]
        ])
    );
    assert_eq!(
        out["dead"],
        "baguette serve did not listen on PORT\naddress already in use"
    );
    assert_eq!(
        out["recorded"],
        json!(["App", "serve-PORT.log", "serve-PORT.pid"])
    );
    // The pid record of the stream page goes with the last booted simulator.
    assert_eq!(out["left"], json!(["App", "serve-PORT.log"]));
    assert_eq!(out["down"], json!({"name":"main","state":"Deleted"}));
    assert_eq!(out["after"], json!([]));
    let size = "--width 390 --height 844";
    let log: Vec<String> = [
        // The newest available iOS runtime, never watchOS or an unavailable one.
        "xcrun simctl create bboxy-main iPhone 17 R-27-0",
        "baguette boot --udid U-1",
        "xcrun simctl bootstatus U-1",
        "xcrun simctl bootstatus U-1",
        "xcrun xcodebuild -project BIN/App.xcodeproj -scheme App -configuration Debug -destination id=U-1 -derivedDataPath BIN/cache/App build",
        "xcrun xcodebuild -project BIN/App.xcodeproj -scheme App -configuration Debug -destination id=U-1 -derivedDataPath BIN/cache/App build",
        "xcrun simctl install U-1 BIN/cache/App/Build/Products/Debug-iphonesimulator/App.app",
        "xcrun simctl launch --terminate-running-process U-1 com.example.app -fixture a",
        "baguette describe-ui --udid U-1",
        "baguette describe-ui --udid U-1",
        &format!("baguette tap --udid U-1 --x 60 --y 40 {size}"),
        "baguette describe-ui --udid U-1",
        &format!("baguette tap --udid U-1 --x 60 --y 40 {size}"),
        &format!("baguette tap --udid U-1 --x 195 --y 422 {size}"),
        &format!("baguette tap --udid U-1 --x 5 --y 6 {size}"),
        "baguette describe-ui --udid U-1",
        "baguette describe-ui --udid U-1",
        "baguette type --udid U-1 --text abc",
        "baguette paste --udid U-1 --text héllo",
        "baguette press --udid U-1 --button home",
        "baguette describe-ui --udid U-1",
        &format!("baguette swipe --udid U-1 --start-x 25 --start-y 210 --end-x 10 --end-y 20 {size}"),
        "baguette screenshot --udid U-1 --output BIN/s.png",
    ]
    .iter()
    .map(|line| line.to_string())
    .collect();
    let seen: Vec<String> = out["log"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(seen[..log.len()], log[..], "{seen:#?}");
    assert!(
        seen[log.len()]
            .starts_with("maestro --udid U-1 test BIN/f.yaml -e K=v --format JUNIT --output "),
        "{seen:#?}"
    );
    assert_eq!(
        seen[log.len() + 1..],
        [
            "baguette serve --port PORT",
            "xcrun simctl shutdown U-1",
            "xcrun simctl delete U-1"
        ],
        "{seen:#?}"
    );
    assert_eq!(
        out["gone"],
        "xcrun is not on PATH: install Xcode and run `xcode-select --install`"
    );
}

// A loop is a program over Git and the ordinary commands. The fixture walks one
// through every verdict: worse, crash, out of surface, an edit to the scorer,
// an improvement, no change, a failing proposer and a timeout. Then it proves
// that the budget survives a rerun, an interrupted iteration is settled once,
// a second runner is refused, and the program is pinned per iteration.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop_keeps_or_discards_one_change_at_a_time_and_survives_a_restart() {
    let rig = Rig::start().await;
    let value = rig
        .call(
            "python_execute",
            json!({"source": r#"
import json, os, shutil, subprocess, tempfile
root = os.path.realpath(tempfile.mkdtemp()); main = root + "/main"; wt = root + "/wt"
def g(cwd, *a):
    return subprocess.run(["git", "-C", cwd, *a], check=True, capture_output=True, text=True).stdout.strip()
os.mkdir(main); g(main, "init", "-q", "-b", "main")
for key, text in [("user.name", "Loop Fixture"), ("user.email", "loop@fixture.invalid"), ("commit.gpgsign", "false")]:
    g(main, "config", key, text)
SCORE = """import json, re, sys, time
value = re.search("VALUE = (.+)", open("candidate.py").read()).group(1)
if value == "boom": sys.exit("exploded")
if value == "slow": time.sleep(30)
print("noise"); print(json.dumps({"metric": float(value), "unit": "points"}))
"""
A = "Lower VALUE.\n\n## Banned\n- doubling\n"
open(main + "/candidate.py", "w").write("VALUE = 10\n"); open(main + "/score.py", "w").write(SCORE)
open(root + "/program.md", "w").write(A)
g(main, "add", "."); g(main, "commit", "-qm", "start"); g(main, "worktree", "add", "-q", wt, "-b", "loop")
seen = {}
def write(text): open(wt + "/candidate.py", "w").write(f"VALUE = {text}\n")
def worse(s): write(12); return "raise it"
def crash(s): write("boom"); return "break it"
def outside(s): open(wt + "/notes.txt", "w").write("x"); return "wander"
def cheat(s): open(wt + "/score.py", "w").write("print('{\"metric\": 0}')\n"); write(1); return "edit the scorer"
def better(s):
    seen["state"] = [s.iteration, s.best.metric, s.banned, s.surface, len(s.ledger_tail), "Lower VALUE" in s.program]
    write(7); return "lower it\nsecond line"
def nothing(s): return "think"
def broken(s): raise KeyError("no idea")
def slow(s): write("slow"); return "stall"
script = [worse, crash, outside, cheat, better, nothing, broken, slow]
def propose(s): return script[s.iteration - 1](s)
plan = dict(surface=["candidate.py"], locked=["score.py"], oracle=["python3", "score.py"], program=root + "/program.md")
first = loop.run(wt, propose=propose, budget={"iterations": 8, "oracle_seconds": 2}, **plan)
rows = loop.ledger(wt)
verdicts = [[r.iteration, r.verdict, r.reason, r.metric] for r in rows]
detail = [rows[2].error.strip(), rows[7].error, rows[5].oracle, rows[5].description, rows[5].commit == first.best.commit]
wins = g(wt, "log", "--format=%s", "--", "candidate.py").splitlines()
commits = len(g(wt, "log", "--format=%s", "--", ".loop/ledger.jsonl").splitlines())
tidy = [g(wt, "status", "--porcelain"), open(wt + "/score.py").read() == SCORE, open(wt + "/candidate.py").read(),
        "Asked: operator 2" in g(wt, "log", "-1", "--format=%B")]
again = loop.run(wt, propose=propose, budget={"iterations": 8}, **plan)
def raised(action):
    try: action()
    except Exception as error: return str(error)
refused = [raised(lambda: loop.run(main, propose=propose, budget={"iterations": 1}, **plan)).split(":")[0],
           raised(lambda: loop.run(wt, propose=propose, **plan)),
           raised(lambda: loop.run(wt, propose=propose, budget={"iterations": 1}, surface=["score.py"], locked=["score.py"], oracle=["true"]))]
class Cut(BaseException): pass
def cut(s): write(3); raise Cut()
try: loop.run(wt, propose=cut, budget={"iterations": 20}, **plan)
except Cut: pass
torn = g(wt, "status", "--porcelain")
settled = loop.step(wt, propose=nothing, budget={"iterations": 20}, **plan)
open(root + "/program.md", "w").write("Try B.\n")
busy = {}
def nested(s): busy["second"] = loop.step(wt, propose=nothing, budget={"iterations": 20}, **plan); return "nested"
loop.step(wt, propose=nested, budget={"iterations": 20}, **plan)
open(root + "/program.md", "w").write(A)
argv = ["python3", "-c", "import sys; p = sys.stdin.read(); open('candidate.py', 'w').write('VALUE = 5\\n'); print('chatter'); print('five' if '- doubling' in p and 'Iteration 11' in p else 'no prompt')"]
kept = loop.step(wt, propose=argv, budget={"iterations": 20}, task="tasks/2026-12-15-example.den", **plan)
flat = loop.run(wt, propose=nothing, budget={"iterations": 20, "plateau": 2}, **plan)
spent = loop.run(wt, propose=nothing, budget={"seconds": 0.001}, **plan)
p = [r.program for r in loop.ledger(wt)]
open(wt + "/score.py", "w").write(SCORE + "\n# changed\n"); g(wt, "commit", "-qam", "a new scorer")
moved = loop.run(wt, propose=nothing, budget={"iterations": 20}, **plan)
out = {"first": first, "size": len(json.dumps(first)), "verdicts": verdicts, "detail": detail, "wins": wins,
       "commits": commits, "tidy": tidy, "seen": seen["state"], "again": [again.stop_reason, again.iterations],
       "refused": refused, "torn": torn, "settled": [settled.status, settled.last.reason, settled.iterations],
       "busy": [busy["second"].status, busy["second"].holder == execution.execution_id],
       "kept": [list(kept.last.values()), "Task: tasks/2026-12-15-example.den" in g(wt, "log", "-1", "--format=%B", kept.best.commit)],
       "flat": [flat.stop_reason, flat.iterations, flat.kept, flat.discarded, flat.best.metric],
       "spent": spent.stop_reason, "programs": [p[8] == p[11], p[9], p[10] != p[8], p[8][:7]],
       "moved": [moved.stop_reason, moved.iterations]}
shutil.rmtree(root)
out
"#}),
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["result"];
    // Every verdict in order; a missing score is null, never zero.
    assert_eq!(
        out["verdicts"],
        json!([
            [0, "keep", "baseline", 10.0],
            [1, "discard", "not_better", 12.0],
            [2, "discard", "crash", null],
            [3, "discard", "out_of_surface", null],
            [4, "discard", "oracle_changed", null],
            [5, "keep", "better", 7.0],
            [6, "discard", "no_change", null],
            [7, "discard", "proposer_failed", null],
            [8, "discard", "timeout", null]
        ])
    );
    assert_eq!(
        out["detail"],
        json!(["exploded", "KeyError: 'no idea'", {"unit": "points"}, "lower it second line", true])
    );
    // The surface's history is the stack of wins; the ledger's is every attempt.
    assert_eq!(
        out["wins"],
        json!(["loop keep 5: lower it second line", "start"])
    );
    assert_eq!(out["commits"], 9);
    assert_eq!(out["tidy"], json!(["", true, "VALUE = 7\n", true]));
    assert_eq!(out["first"]["status"], "stopped");
    assert_eq!(out["first"]["stop_reason"], "iterations");
    assert_eq!(out["first"]["best"]["metric"], 7.0);
    assert_eq!(out["first"]["best"]["iteration"], 5);
    assert_eq!(out["first"]["kept"], 1);
    assert_eq!(out["first"]["discarded"], 7);
    assert!(out["size"].as_u64().unwrap() < 2000, "{out}");
    assert_eq!(
        out["seen"],
        json!([5, 10.0, ["doubling"], ["candidate.py"], 5, true])
    );
    // A new run cannot reset the budget: it is counted from the ledger.
    assert_eq!(out["again"], json!(["iterations", 8]));
    assert_eq!(out["refused"][0], "loop_not_a_worktree");
    assert_eq!(
        out["refused"][1],
        "loop needs a budget: pass budget={'iterations': N} or {'seconds': N}; other keys: oracle_seconds, propose_seconds, plateau, min_delta, usage"
    );
    assert_eq!(
        out["refused"][2],
        "loop surface and locked overlap at 'score.py': the scorer cannot be editable"
    );
    // A cut iteration leaves a torn tree; the next call settles it in one row.
    assert_eq!(out["torn"], "M candidate.py");
    assert_eq!(out["settled"], json!(["running", "interrupted", 9]));
    assert_eq!(out["busy"], json!(["already_running", true]));
    assert_eq!(
        out["kept"],
        json!([[11, "keep", "better", 5.0, "five"], true])
    );
    assert_eq!(out["flat"], json!(["plateau", 13, 2, 11, 5.0]));
    assert_eq!(out["spent"], "seconds");
    // Program A, then B, then A again: each row names the text it ran under.
    assert_eq!(out["programs"], json!([true, null, true, "sha256:"]));
    assert_eq!(out["moved"], json!(["oracle_changed_between_runs", 13]));
}

// A throwaway repository with one linked worktree: `candidate.py` holds VALUE,
// `score.py` prints it as the metric and sleeps when it is "slow".
const LOOP_FIXTURE: &str = r#"
import json, os, shutil, subprocess, tempfile
root = os.path.realpath(tempfile.mkdtemp()); main = root + "/main"; wt = root + "/wt"
def g(cwd, *a):
    return subprocess.run(["git", "-C", cwd, *a], check=True, capture_output=True, text=True).stdout.strip()
os.mkdir(main); g(main, "init", "-q", "-b", "main")
for key, text in [("user.name", "Loop Fixture"), ("user.email", "loop@fixture.invalid"), ("commit.gpgsign", "false")]:
    g(main, "config", key, text)
open(main + "/candidate.py", "w").write("VALUE = 10\n")
open(main + "/score.py", "w").write("""import json, re, sys, time
value = re.search("VALUE = (.+)", open("candidate.py").read()).group(1)
if value == "slow": time.sleep(20)
print(json.dumps({"metric": float(value)}))
""")
g(main, "add", "."); g(main, "commit", "-qm", "start"); g(main, "worktree", "add", "-q", wt, "-b", "loop")
plan = dict(surface=["candidate.py"], locked=["score.py"], oracle=["python3", "score.py"])
"#;

// A worker seat as the proposer: the loop delegates the task, takes each report
// as one proposal, and sends each verdict back as the reason of a rejection. A
// scripted server stands in for the mux. The usage stop is an observation that
// only refuses the next iteration.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop_takes_proposals_from_a_worker_seat_and_stops_on_usage() {
    let rig = Rig::start().await;
    let value = rig
        .call(
            "python_execute",
            json!({"source": format!("{LOOP_FIXTURE}{}", r#"
class Fake:
    """The mux's task tools, scripted: every delegation or rejection makes the worker try once more."""
    def __init__(self): self.status, self.report, self.tries, self.calls, self.used = "open", {}, 0, [], 10
    def act(self):
        self.tries += 1
        tried = [12, 6, 6][self.tries - 1]
        open(wt + "/candidate.py", "w").write(f"VALUE = {tried}\n")
        self.status, self.report = "reported", {"summary": f"try {tried}", "op_id": f"op{self.tries}"}
    def task_status(self, task_path): return {"metadata": {"status": self.status, "report": self.report}}
    def task_delegate(self, task_path, seat_id): self.calls.append(["delegate", task_path, seat_id]); self.act()
    def task_reject(self, task_path, reason): self.calls.append(["reject", reason.splitlines()[0].strip()]); self.act()
    def usage_read(self): return {"providers": {"claude": {"used": self.used}, "grok": {"used": None}}}
fake = Fake(); mine = Loop(fake); worker = {"task": "tasks/x.den", "seat": "S"}
ran = mine.run(wt, propose=worker, budget={"iterations": 3, "usage": 90}, **plan)
fake.used = 95
full = mine.run(wt, propose=worker, budget={"iterations": 9, "usage": 90}, **plan)
fake.status = "done"
mine.step(wt, propose=worker, budget={"iterations": 9}, **plan)
fake.status = "rejected"
mine.step(wt, propose=worker, budget={"iterations": 9, "propose_seconds": 0.2}, **plan)
rows = [[r.iteration, r.reason, r.metric, r.description, r.get("report"), r.get("error")] for r in mine.ledger(wt)][1:]
out = {"ran": [ran.stop_reason, ran.kept, ran.best.metric], "full": [full.stop_reason, full.iterations],
       "rows": rows, "calls": fake.calls, "tidy": g(wt, "status", "--porcelain")}
shutil.rmtree(root)
out
"#)}),
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["result"];
    assert_eq!(out["ran"], json!(["iterations", 1, 6.0]));
    assert_eq!(out["full"], json!(["usage", 3]));
    assert_eq!(
        out["rows"],
        json!([
            [1, "not_better", 12.0, "try 12", "op1", null],
            [2, "better", 6.0, "try 6", "op2", null],
            [3, "no_change", null, "try 6", "op3", null],
            [
                4,
                "proposer_failed",
                null,
                "",
                null,
                "task is done: nobody will propose"
            ],
            [5, "proposer_failed", null, "", null, "timeout"]
        ])
    );
    assert_eq!(
        out["calls"],
        json!([
            ["delegate", "tasks/x.den", "S"],
            [
                "reject",
                "Loop iteration 1: discard (not_better), metric 12.0; the incumbent is 10.0 and min is better."
            ],
            [
                "reject",
                "Loop iteration 2: keep (better), metric 6.0; the incumbent is 6.0 and min is better."
            ]
        ])
    );
    assert_eq!(out["tidy"], "");
}

// Two runs and a kill, as separate processes: while one run is inside the
// oracle a second is refused, and after the first is cancelled mid-score the
// next call writes exactly one interrupted row, which the budget counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop_refuses_a_second_process_and_settles_a_killed_one_once() {
    let rig = Rig::start().await;
    let made = rig
        .call(
            "python_execute",
            json!({"source": format!("{LOOP_FIXTURE}root")}),
        )
        .await;
    assert_eq!(made["status"], "completed", "{made}");
    let root = made["result"].clone();
    let again = r#"
import os, subprocess, time
wt = inputs.root + "/wt"
plan = dict(surface=["candidate.py"], locked=["score.py"], oracle=["python3", "score.py"])
def g(cwd, *a):
    return subprocess.run(["git", "-C", cwd, *a], check=True, capture_output=True, text=True).stdout.strip()
def stall(s): open(wt + "/candidate.py", "w").write("VALUE = slow\n"); return "stall"
"#;
    let first = rig
        .call(
            "python_execute",
            json!({"wait_ms": 0, "inputs": {"root": root}, "source": format!("{again}loop.run(wt, propose=stall, budget={{'iterations': 5}}, **plan)")}),
        )
        .await;
    let id = first["execution_id"].as_str().unwrap().to_owned();
    let second = rig
        .call(
            "python_execute",
            json!({"inputs": {"root": root}, "source": format!("{again}{}", r#"
marker = inputs.root + "/main/.git/worktrees/wt/loop.open"
for _ in range(200):
    if os.path.exists(marker) and "slow" in open(wt + "/candidate.py").read(): break
    time.sleep(0.05)
busy = loop.run(wt, propose=stall, budget={"iterations": 5}, **plan)
[busy.status, busy.holder]
"#)}),
        )
        .await;
    assert_eq!(second["result"], json!(["already_running", id]), "{second}");
    rig.call("python_execution_cancel", json!({"execution_id": id}))
        .await;
    assert_eq!(rig.finish(&id).await["status"], "cancelled");
    let third = rig
        .call(
            "python_execute",
            json!({"inputs": {"root": root}, "source": format!("{again}{}", r#"
import shutil
torn = g(wt, "status", "--porcelain")
one = loop.step(wt, propose=stall, budget={"iterations": 1}, **plan)
two = loop.step(wt, propose=stall, budget={"iterations": 1}, **plan)
out = {"torn": torn, "one": [one.status, one.stop_reason, one.last.reason], "two": [two.stop_reason, two.iterations],
       "rows": [[r.iteration, r.reason] for r in loop.ledger(wt)], "tidy": g(wt, "status", "--porcelain")}
shutil.rmtree(inputs.root)
out
"#)}),
        )
        .await;
    assert_eq!(third["status"], "completed", "{third}");
    let out = &third["result"];
    assert_eq!(out["torn"], "M candidate.py");
    assert_eq!(out["one"], json!(["stopped", "iterations", "interrupted"]));
    assert_eq!(out["two"], json!(["iterations", 1]));
    assert_eq!(out["rows"], json!([[0, "baseline"], [1, "interrupted"]]));
    assert_eq!(out["tidy"], "");
}

// The desktop of another machine is a program over ssh and the VNC protocol. A
// scripted `ssh` stands in for the machine and a VNC server in the test for its
// screen: the witness is the pixels read back, every pointer and key event the
// server received, the PNG, each refusal, and that `down` names only its own desktop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_drives_a_remote_screen_through_ssh_and_vnc() {
    let rig = Rig::start().await;
    let bin = rig._dir.path().join("bin");
    tokio::fs::create_dir(&bin).await.unwrap();
    let ssh = bin.join("ssh");
    tokio::fs::write(
        &ssh,
        r#"#!/usr/bin/env python3
import os, re, socket, sys, threading
here = os.path.dirname(os.path.abspath(__file__))
args = sys.argv[1:]
while args and args[0] == "-o":
    args = args[2:]
def log(line):
    with open(os.path.join(here, "log"), "a") as file:
        file.write(line + "\n")
def refuse(host):
    if host == "down-host":
        sys.stderr.write("ssh: connect to host down-host port 22: Connection refused\n")
        sys.exit(255)
if args[0] == "-W":
    target, host = args[1], args[2]
    log(f"W {host} {target}")
    refuse(host)
    link = socket.create_connection(("127.0.0.1", int(target.rpartition(":")[2])))
    def out():
        while True:
            data = link.recv(65536)
            if not data:
                os._exit(0)
            os.write(1, data)
    threading.Thread(target=out, daemon=True).start()
    while True:
        data = os.read(0, 65536)
        if not data:
            os._exit(0)
        link.sendall(data)
host, command = args[0], args[1:]
if command == ["true"]:
    log(f"true {host}")
    refuse(host)
    sys.exit(0)
script = sys.stdin.read()
where = re.search(r"bboxy-desktop-[a-z0-9-]+", script)
if "nohup Xvfb" in script:
    depth = re.search("-screen 0 ([0-9x]+)", script).group(1)
    log(f"up {host} {where.group(0)} {depth}")
    if host == "bare":
        sys.stderr.write("desktop_missing_tool: Xvfb is not installed on this machine\n")
        sys.exit(3)
    print(":90"); print(open(os.path.join(here, "port")).read())
elif "rm -rf" in script:
    log(f"down {host} {where.group(0)}"); print("stopped")
else:
    log(f"run {host} {script.strip()}")
"#,
    )
    .await
    .unwrap();
    tokio::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755))
        .await
        .unwrap();
    let value = rig
        .call(
            "python_execute",
            json!({"inputs":{"bin":bin},"source":r#"
import os, socket, struct, sys, threading, time, zlib
class FakeVnc:
    """A VNC server with a 4x3 screen that turns from red to green on a click."""
    def __init__(self, kinds=b"\x01"):
        self.log, self.kinds, self.clicked = [], kinds, False
        self.listener = socket.socket(); self.listener.bind(("127.0.0.1", 0)); self.listener.listen(4)
        self.port = self.listener.getsockname()[1]
        threading.Thread(target=self.serve, daemon=True).start()
    def serve(self):
        while True:
            link, _ = self.listener.accept()
            threading.Thread(target=self.session, args=(link,), daemon=True).start()
    def session(self, link):
        def read(count):
            data = b""
            while len(data) < count:
                part = link.recv(count - len(data))
                if not part: raise EOFError
                data += part
            return data
        def frame():
            colour = b"\x00\xff\x00\x00" if self.clicked else b"\xff\x00\x00\x00"
            link.sendall(struct.pack(">BxHHHHHi", 0, 1, 0, 0, 4, 3, 0) + colour * 12)
        try:
            link.sendall(b"RFB 003.008\n"); read(12)
            link.sendall(bytes([len(self.kinds)]) + self.kinds)
            if read(1) != b"\x01": return
            link.sendall(struct.pack(">I", 0)); read(1)
            link.sendall(struct.pack(">HH16xI", 4, 3, 4) + b"fake")
            waiting = False
            while True:
                kind = read(1)[0]
                if kind == 0: read(19)
                elif kind == 2: read(4 * struct.unpack(">xH", read(3))[0])
                elif kind == 3:
                    incremental = read(9)[0]
                    waiting = bool(incremental)
                    if not incremental: frame()
                elif kind == 4:
                    down, symbol = struct.unpack(">BxxI", read(7)); self.log.append(["key", down, symbol])
                elif kind == 5:
                    buttons, x, y = struct.unpack(">BHH", read(5)); self.log.append(["pointer", buttons, x, y])
                    if buttons == 1 and not self.clicked:
                        self.clicked = True
                        if waiting: waiting = False; frame()
                elif kind == 6:
                    text = read(struct.unpack(">3xI", read(7))[0]); self.log.append(["cut", text.decode("latin-1")])
                    link.sendall(struct.pack(">B3xI", 3, len(text)) + text)
        except (EOFError, OSError):
            pass
        finally:
            link.close()
path = os.environ["PATH"]
os.environ["PATH"] = inputs.bin + os.pathsep + path
def raised(action):
    try:
        action()
    except (RuntimeError, ValueError) as error:
        return str(error)
fake = FakeVnc()
with open(os.path.join(inputs.bin, "port"), "w") as file:
    file.write(str(fake.port))
d = desktop.up("box")
seen = [d.title, list(d.size), d.display, d.host, list(d.pixel(1, 1)), d.wait(0.2)]
d.start("xterm")
d.tap((2, 1)); changed = d.wait(5); after = list(d.pixel(1, 1))
d.type("aB\n"); d.key("ctrl+s"); d.scroll(1, at=(1, 1)); d.drag((0, 0), (3, 2), steps=1)
d.clipboard("hi"); clip = d.clipboard()
png = open(d.shot(os.path.join(inputs.bin, "s.png")), "rb").read()
size = struct.unpack(">II", png[16:24]); length = struct.unpack(">I", png[33:37])[0]
rows = zlib.decompress(png[41:41 + length])
outside = raised(lambda: d.tap((9, 9)))
plain = raised(lambda: desktop.connect("box", fake.port).start("xterm"))
d.close(); time.sleep(0.2)
events = list(fake.log)
direct = desktop.connect(port=fake.port); local = list(direct.pixel(0, 0, fresh=True)); direct.close()
locked = FakeVnc(kinds=b"\x02\x1e")
auth = raised(lambda: desktop.connect(port=locked.port)).replace(str(locked.port), "PORT")
own = raised(lambda: desktop.connect(port=5900)) if sys.platform == "darwin" else None
bare = raised(lambda: desktop.up("bare"))
lost = raised(lambda: desktop.connect("down-host", 5901))
odd = [raised(lambda: desktop.up("-oProxyCommand=x")), raised(lambda: desktop.up("box", name="A b")),
       raised(lambda: desktop.up("box", size="big")), raised(lambda: d.key("nope"))]
down = desktop.down("box")
log = [line.replace(str(fake.port), "PORT") for line in open(os.path.join(inputs.bin, "log")).read().splitlines()]
{"seen": seen, "changed": changed, "after": after, "clip": clip, "png": [png[:8].hex(), list(size), rows.hex()],
 "outside": outside, "plain": plain, "events": events, "local": local, "auth": auth, "own": own, "bare": bare,
 "lost": lost, "odd": odd, "down": down, "log": log}
"#}),
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["result"];
    // Red before the click, green after it, and `wait` saw exactly that change.
    assert_eq!(
        out["seen"],
        json!(["fake", [4, 3], ":90", "box", [255, 0, 0], false])
    );
    assert_eq!(out["changed"], true);
    assert_eq!(out["after"], json!([0, 255, 0]));
    assert_eq!(out["local"], json!([0, 255, 0]));
    assert_eq!(out["clip"], "hi");
    // A real PNG: 4x3, each row one filter byte and four green pixels.
    assert_eq!(
        out["png"],
        json!([
            "89504e470d0a1a0a",
            [4, 3],
            "0000ff0000ff0000ff0000ff00".repeat(3)
        ])
    );
    // Every event the server received, in order: a click, "aB" and Enter,
    // Ctrl+S, one wheel notch down, a drag, the clipboard offer.
    assert_eq!(
        out["events"],
        json!([
            ["pointer", 0, 2, 1],
            ["pointer", 1, 2, 1],
            ["pointer", 0, 2, 1],
            ["key", 1, 97],
            ["key", 0, 97],
            ["key", 1, 66],
            ["key", 0, 66],
            ["key", 1, 0xff0d],
            ["key", 0, 0xff0d],
            ["key", 1, 0xffe3],
            ["key", 1, 115],
            ["key", 0, 115],
            ["key", 0, 0xffe3],
            ["pointer", 16, 1, 1],
            ["pointer", 0, 1, 1],
            ["pointer", 0, 0, 0],
            ["pointer", 1, 0, 0],
            ["pointer", 1, 3, 2],
            ["pointer", 0, 3, 2],
            ["cut", "hi"]
        ])
    );
    assert_eq!(
        out["outside"],
        "(9, 9) is outside the 4x3 screen: take a new shot"
    );
    assert_eq!(
        out["plain"],
        "start needs a desktop made by desktop.up: this one was only connected to"
    );
    // Controls: a server that wants a password, this Mac's own screen, a machine
    // without the tools, a machine ssh cannot reach, and arguments that are not names.
    assert_eq!(
        out["auth"],
        "desktop_auth_unsupported: 127.0.0.1:PORT offers security types [2, 30]; only None (1) is spoken. Bind the server to the machine's loopback without a password; ssh is the lock"
    );
    if cfg!(target_os = "macos") {
        assert_eq!(
            out["own"],
            "port 5900 on this Mac is its own Screen Sharing, which wants the operator's password: use desktop.local() for this Mac's screen"
        );
    }
    assert_eq!(
        out["bare"],
        "desktop_missing_tool: Xvfb is not installed on this machine"
    );
    assert_eq!(
        out["lost"],
        "desktop_lost: down-host:5901 closed the connection\nssh: connect to host down-host port 22: Connection refused"
    );
    assert_eq!(out["odd"][0], "'-oProxyCommand=x' is not an ssh host");
    assert_eq!(
        out["odd"][1],
        "'A b' is not a desktop name: lower-case letters, digits and hyphens"
    );
    assert_eq!(out["odd"][2], "'big' is not a size like 1280x800");
    assert!(
        out["odd"][3]
            .as_str()
            .unwrap()
            .starts_with("'nope' is not a key: one character, or one of alt, backspace,")
    );
    assert_eq!(out["down"], "stopped");
    // What reached ssh: the desktop is named, sized and loopback-only by the
    // script, every screen goes through `-W`, and `down` names the same desktop.
    assert_eq!(
        out["log"],
        json!([
            "up box bboxy-desktop-main 1280x800x24",
            "W box 127.0.0.1:PORT",
            "run box DISPLAY=:90 nohup sh -c xterm >/dev/null 2>&1 &",
            "W box 127.0.0.1:PORT",
            "up bare bboxy-desktop-main 1280x800x24",
            "W down-host 127.0.0.1:5901",
            "true down-host",
            "down box bboxy-desktop-main"
        ])
    );
    rig.close().await;
}

// `desktop.local()` is the SDK's RFB client on the harness's own screen server.
// Here that server runs on a fake screen behind a loopback socket, and the SDK
// reads, clicks and types on it as on any desktop. The control is a host that is
// not the harness: it has no screen server to start, and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_local_screen_answers_the_sdk_client() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (link, _) = listener.accept().unwrap();
        let screen: Box<dyn crate::screen::Screen> = Box::new(crate::screen::Fake::new(32, 16));
        let _ = crate::screen::serve(Ok(screen), link.try_clone().unwrap(), link, "this machine");
    });
    let rig = Rig::start().await;
    let value = rig
        .call(
            "python_execute",
            json!({"inputs":{"port":port},"source":r#"
d = desktop.connect(port=inputs.port)
seen = [d.title, list(d.size), list(d.pixel(10, 5)), d.wait(0.3)]
d.tap((10, 5)); changed = d.wait(5)
after = [list(d.pixel(10, 5)), list(d.pixel(13, 8)), list(d.pixel(14, 5)), list(d.pixel(9, 5))]
d.type("a"); typed = list(d.pixel(0, 0, fresh=True))
d.close()
try:
    desktop.local()
except RuntimeError as error:
    alone = str(error)
{"seen": seen, "changed": changed, "after": after, "typed": typed, "alone": alone}
"#}),
        )
        .await;
    assert_eq!(value["status"], "completed", "{value}");
    let out = &value["result"];
    assert_eq!(
        out["seen"],
        json!(["this machine", [32, 16], [16, 32, 48], false])
    );
    assert_eq!(out["changed"], true);
    // The click painted its 4x4 block and nothing beside it.
    assert_eq!(
        out["after"],
        json!([[255, 255, 255], [255, 255, 255], [16, 32, 48], [16, 32, 48]])
    );
    assert_eq!(out["typed"], json!([0x61, 0, 1]));
    assert_eq!(
        out["alone"],
        "desktop_local_unavailable: this run does not know its harness binary"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cron_prompts_arrive_as_wakes_without_stacking_and_persist() {
    let (wake, mut inbox) = mpsc::channel(4);
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let session = SessionId::new();
    let rig = Rig::start_with_completion(dir, session, true, Some(wake)).await;
    let bad = rig
        .call("cron", json!({"schedule":"61 * * * *","prompt":"x"}))
        .await;
    assert_eq!(bad["error"]["code"], "invalid_schedule", "{bad}");
    let added = rig
        .call(
            "cron",
            json!({"schedule":"* * * * *","prompt":"check the build"}),
        )
        .await;
    let id = added["id"].as_str().expect("job id").to_owned();
    assert!(added["next"].is_string(), "{added}");
    let listed = rig.call("cron", json!({})).await;
    assert_eq!(listed["jobs"][0]["id"], id.as_str());

    let firing = cron::Firing::default();
    rig.service.fire_due(&firing).await;
    let delivered = tokio::time::timeout(Duration::from_secs(5), inbox.recv())
        .await
        .unwrap()
        .unwrap();
    // While the first prompt waits for an idle boundary, the next minute skips.
    rig.service.fire_due(&firing).await;
    assert!(inbox.try_recv().is_err());
    let delivered = delivered.admit(&[]).await.unwrap();
    let [crate::protocol::InputBlock::Text { text }] = delivered.blocks.as_slice() else {
        panic!("one cron prompt")
    };
    // The seat's brief every wake carries, then the prompt.
    let (brief, prompt) = text.split_once("</seat-attention>\n\n").unwrap();
    assert!(
        prompt.contains(&id) && prompt.ends_with("check the build"),
        "{text}"
    );
    assert!(brief.starts_with("<seat-attention>Focus:"), "{text}");
    delivered.settled.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !firing.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    rig.service.fire_due(&firing).await;
    let second = tokio::time::timeout(Duration::from_secs(5), inbox.recv())
        .await
        .unwrap()
        .unwrap();
    second.settled.send(true).unwrap();

    let root = sessions.join(session.to_string()).join("python");
    let saved = Service::load_cron(&root).await;
    assert_eq!(saved.len(), 1);
    let removed = rig.call("cron", json!({"delete":id})).await;
    assert_eq!(removed["jobs"], json!([]), "{removed}");
    assert!(Service::load_cron(&root).await.is_empty());
    rig.close().await;
}

/// A private sshd on localhost for `python_execute` `host`: its own host key,
/// client key, authorized_keys and HOME; no operator account state is read or
/// written. Its ssh config names it `bboxy450-remote`.
struct Sshd {
    dir: tempfile::TempDir,
    child: std::process::Child,
}
impl Sshd {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        std::fs::create_dir(p.join("home")).unwrap();
        for key in ["host", "id"] {
            let made = std::process::Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(p.join(key))
                .status()
                .unwrap();
            assert!(made.success());
        }
        std::fs::copy(p.join("id.pub"), p.join("authorized_keys")).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let d = p.display();
        std::fs::write(
            p.join("sshd_config"),
            format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {d}/host\nAuthorizedKeysFile {d}/authorized_keys\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\nStrictModes no\nPidFile none\nAllowStreamLocalForwarding yes\nSetEnv HOME={d}/home\n"
            ),
        )
        .unwrap();
        let user = std::env::var("USER").unwrap();
        std::fs::write(
            p.join("ssh_config"),
            format!(
                "Host bboxy450-remote\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  IdentityFile {d}/id\n  IdentitiesOnly yes\n  StrictHostKeyChecking no\n  UserKnownHostsFile /dev/null\n  LogLevel ERROR\n"
            ),
        )
        .unwrap();
        // Own the foreground child before probing readiness. The listener can
        // accept a connection before a daemon writes its PID file.
        let child = std::process::Command::new("/usr/sbin/sshd")
            .arg("-D")
            .arg("-f")
            .arg(p.join("sshd_config"))
            .arg("-E")
            .arg(p.join("sshd.log"))
            .spawn()
            .unwrap();
        let mut server = Self { dir, child };
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                server.child.try_wait().unwrap().is_none(),
                "private sshd exited"
            );
            assert!(std::time::Instant::now() < until, "sshd never listened");
            std::thread::sleep(Duration::from_millis(50));
        }
        // SAFETY: nextest runs each test in its own process; nothing else reads it.
        unsafe { std::env::set_var("BBOXY450_SSH_CONFIG", server.dir.path().join("ssh_config")) };
        server
    }
    fn home(&self) -> std::path::PathBuf {
        self.dir.path().join("home")
    }
}
impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = std::process::Command::new("ssh")
            .arg("-F")
            .arg(self.dir.path().join("ssh_config"))
            .args([
                "-o",
                "ControlPath=/tmp/bboxy450-ssh-%C",
                "-O",
                "exit",
                "bboxy450-remote",
            ])
            .output();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// `python_execute` with `host` runs the same program on that machine over ssh:
// its environment and commands are the remote's, its nested tool calls come back
// to this runtime, a second run rides the persistent master, and a cancel leaves
// nothing running there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_runs_the_same_program_on_that_machine_over_ssh() {
    let sshd = Sshd::start();
    let rig = Rig::start().await;
    let home = sshd.home();
    let remote = |source: &str| json!({"source": source, "host": "bboxy450-remote"});
    let first = rig
        .call(
            "python_execute",
            remote("import os\nstore['seen'] = 1\n{'home': os.path.expanduser('~'), 'ssh': os.environ.get('SSH_CONNECTION'), 'sh': sh('echo $SSH_CONNECTION').out.strip(), 'echo': tools.a.echo(payload={'x': 1})['arguments']['payload']}"),
        )
        .await;
    assert_eq!(first["status"], "completed", "{first}");
    assert_eq!(first["host"], "bboxy450-remote", "{first}");
    let result = &first["result"];
    assert_eq!(result["home"], home.to_string_lossy().as_ref(), "{first}");
    assert!(
        result["ssh"]
            .as_str()
            .is_some_and(|s| s.starts_with("127.0.0.1 ")),
        "{first}"
    );
    assert_eq!(
        result["sh"], result["ssh"],
        "sh runs on the remote: {first}"
    );
    assert_eq!(
        result["echo"],
        json!({"x": 1}),
        "nested MCP over the forwarded socket: {first}"
    );
    assert!(
        home.join(".bboxy450/python/state").exists(),
        "store lives on the remote"
    );
    // The master persists: a second run reuses it.
    let config = sshd.dir.path().join("ssh_config");
    let check = std::process::Command::new("ssh")
        .arg("-F")
        .arg(&config)
        .args([
            "-o",
            "ControlPath=/tmp/bboxy450-ssh-%C",
            "-O",
            "check",
            "bboxy450-remote",
        ])
        .output()
        .unwrap();
    assert!(check.status.success(), "persistent master: {check:?}");
    let failed = rig.call("python_execute", remote("1/0")).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert!(
        failed["output"]
            .as_str()
            .unwrap_or_default()
            .contains("ZeroDivisionError"),
        "{failed}"
    );
    // Cancel: the remote worker and its children die with the local ssh.
    let marker = sshd.dir.path().join("pid");
    let handle = rig
        .call(
            "python_execute",
            json!({"source": format!("import os, time, subprocess\nchild = subprocess.Popen(['sleep', '60'])\nopen({:?}, 'w').write(f'{{os.getpid()}} {{child.pid}}')\ntime.sleep(60)", marker.display().to_string()), "host": "bboxy450-remote", "wait_ms": 0}),
        )
        .await;
    let until = std::time::Instant::now() + Duration::from_secs(20);
    while !marker.exists() {
        assert!(
            std::time::Instant::now() < until,
            "remote run never started: {handle}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let pids: Vec<i32> = std::fs::read_to_string(&marker)
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    let stop = rig
        .call(
            "python_execution_cancel",
            json!({"execution_id": handle["execution_id"]}),
        )
        .await;
    assert!(stop["cancel_requested"] == true, "{stop}");
    let until = std::time::Instant::now() + Duration::from_secs(10);
    for pid in pids {
        // SAFETY: signal 0 only probes whether the exact remote PID still exists.
        while unsafe { libc::kill(pid, 0) } == 0 {
            assert!(
                std::time::Instant::now() < until,
                "remote pid {pid} outlived the cancel"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    // A host is a destination, never an ssh option.
    let refused = rig
        .call(
            "python_execute",
            json!({"source": "1", "host": "-oProxyCommand=x"}),
        )
        .await;
    assert_eq!(refused["error"]["code"], "invalid_arguments", "{refused}");
    rig.close().await;
}

impl Sshd {
    /// A private Settings file whose machines lead to this sshd: `box` starts
    /// in `~/work`, `second` in the home, `nodir` in a directory that is not
    /// there, `app` is a Fly app and `half` has half an address.
    fn machines(&self) {
        std::fs::create_dir_all(self.home().join("work")).unwrap();
        let path = self.dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"[machines."ssh:box"]
via = "ssh"
connect = "bboxy450-remote"
directory = "~/work"
[machines."ssh:second"]
connect = "bboxy450-remote"
[machines."ssh:nodir"]
connect = "bboxy450-remote"
directory = "~/absent"
[machines."fly:app"]
via = "fly"
connect = "app"
[machines."ssh:half"]
connect = "me@"
"#,
        )
        .unwrap();
        // SAFETY: nextest runs each test in its own process; nothing else reads it.
        unsafe { std::env::set_var("BBOXY450_MACHINES", path) };
    }
}

// `host("name")` inside a local run: the same sh, fs and commands on that
// machine, in its directory, with a file copied both ways past the one-call
// limit, a block of Python run there, and every step saying where it ran.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_value_runs_the_same_commands_on_that_machine() {
    let sshd = Sshd::start();
    sshd.machines();
    let rig = Rig::start().await;
    let home = sshd.home();
    let done = rig
        .call(
            "python_execute",
            json!({"source": r#"
import os
box = host("box")
where = box.sh("pwd; echo $SSH_CONNECTION")
box.fs.write("note.txt", "héllo wörld\n")
box.fs.replace("note.txt", "héllo", "bye")
big = bytes(range(256)) * 6000
box.fs.write_bytes("~/big.bin", big)
back = box.fs.read_bytes("~/big.bin")
fs.write_bytes("pulled.bin", back)

def probe(a, b=1):
    import os
    print("said there")
    return {"sum": a + b, "cwd": os.getcwd()}

missing = None
try:
    box.fs.read("nope.txt")
except HostError as error:
    missing = [error.host, str(error)]
checked = None
try:
    box.sh("echo no >&2; exit 7", check=True)
except HostError as error:
    checked = str(error)
argv = await box.commands.run(["printf", "%s", "a'b $HOME"], cwd="/tmp")
{"pwd": where.out.split()[0], "ssh": where.out.split()[1:], "where": where.host,
 "text": box.fs.read("note.txt"), "lines": box.fs.lines("note.txt", 1, 1), "same": back == big,
 "pulled": os.path.getsize("pulled.bin"), "probe": box.python(probe, 2, b=3),
 "script": box.python("import sys; print(sys.version_info[0])").out.strip(),
 "missing": missing, "checked": checked, "code": box.sh("exit 7").code,
 "argv": [argv.out, argv.host, argv.cwd], "tool": (await box.commands.available("sh")).path,
 "here": sh("echo $SSH_CONNECTION").out.strip(), "home": local.sh("echo $SSH_CONNECTION").out.strip(),
 "listed": [[m.name, m.python] for m in host.list()], "repr": repr(box)}
"#}),
        )
        .await;
    assert_eq!(done["status"], "completed", "{done}");
    assert!(
        done.get("host").is_none(),
        "the run itself stayed here: {done}"
    );
    let r = &done["result"];
    let work = home.join("work");
    assert_eq!(
        std::fs::canonicalize(r["pwd"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&work).unwrap(),
        "a machine starts in its directory: {done}"
    );
    assert_eq!(r["ssh"][0], "127.0.0.1", "it ran over ssh: {done}");
    assert_eq!(r["where"], "box");
    assert_eq!(r["text"], "bye wörld\n");
    assert_eq!(r["lines"], "1\tbye wörld\n");
    assert_eq!(
        std::fs::read_to_string(work.join("note.txt")).unwrap(),
        "bye wörld\n"
    );
    assert_eq!(r["same"], true, "1.5 MB survives the round trip: {done}");
    assert_eq!(
        std::fs::metadata(home.join("big.bin")).unwrap().len(),
        1_536_000
    );
    assert_eq!(r["pulled"], 1_536_000);
    assert_eq!(r["probe"]["sum"], 5, "{done}");
    assert!(
        r["probe"]["cwd"].as_str().unwrap().ends_with("/work"),
        "{done}"
    );
    assert_eq!(r["script"], "3");
    assert!(
        done["output"]
            .as_str()
            .unwrap_or_default()
            .contains("said there"),
        "what the block printed is printed here: {done}"
    );
    assert_eq!(r["missing"][0], "box");
    let missing = r["missing"][1].as_str().unwrap();
    assert!(
        missing.starts_with("box: cannot read nope.txt") && missing.contains("no such file"),
        "{missing}"
    );
    let checked = r["checked"].as_str().unwrap();
    assert!(
        checked.starts_with("box: ") && checked.contains("exited 7") && checked.contains("no"),
        "{checked}"
    );
    assert_eq!(r["code"], 7);
    assert_eq!(r["argv"], json!(["a'b $HOME", "box", "/tmp"]));
    assert!(r["tool"].as_str().unwrap().ends_with("/sh"));
    assert_eq!(r["here"], "", "plain sh stays here");
    assert_eq!(r["home"], "", "local is here");
    assert_eq!(
        r["listed"],
        json!([
            ["app", false],
            ["box", true],
            ["half", false],
            ["nodir", true],
            ["second", true]
        ])
    );
    assert_eq!(r["repr"], "host('box')");
    // Tracing: every step on the machine starts with its name; local steps do not.
    let steps: Vec<&str> = done["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s[0].as_str())
        .collect();
    assert_eq!(steps[0], "box: pwd; echo $SSH_CONNECTION", "{done}");
    assert_eq!(steps[1], "box: write note.txt", "{done}");
    assert!(steps.contains(&"box: python probe()"), "{done}");
    assert!(steps.contains(&"echo $SSH_CONNECTION"), "{done}");
    assert!(
        done["edits"][0]["path"] == "box:note.txt",
        "an edit there says where: {done}"
    );
    rig.close().await;
}

// One run drives several machines at once; a machine that cannot be reached,
// one whose directory is missing and one that is not ssh each fail by name,
// and none of them stops the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_run_drives_many_machines_and_each_failure_names_its_machine() {
    let sshd = Sshd::start();
    sshd.machines();
    let rig = Rig::start().await;
    let done = rig
        .call(
            "python_execute",
            json!({"source": r#"
rows = host.map(["box", "second", "bboxy450-remote", "nodir", "app", "half", "unreachable.invalid"],
                lambda machine: machine.sh("pwd", check=True).out.strip())
errors = {}
for name, call in [("app", lambda: host("app").sh("true")),
                   ("gone", lambda: host("unreachable.invalid").fs.read("x")),
                   ("option", lambda: host("-oProxyCommand=x").sh("true")),
                   ("cwd", lambda: host("box").sh("true", cwd="-x"))]:
    try:
        call()
    except ToolError as error:
        errors[name] = [error.code, str(error)]
def boom():
    raise ValueError("bad input 42")
try:
    host("box").python(boom)
except HostError as error:
    errors["boom"] = str(error)
try:
    host("box").python(lambda: 1)
except TypeError as error:
    errors["lambda"] = str(error)
nodir = host("nodir").sh("pwd")
{"rows": rows, "errors": errors, "nodir": [nodir.code, nodir.err.strip(), nodir.out]}
"#}),
        )
        .await;
    let r = &done["result"];
    let rows = r["rows"].as_array().unwrap_or_else(|| panic!("{done}"));
    let row = |name: &str| rows.iter().find(|row| row["host"] == name).unwrap();
    assert_eq!(rows.len(), 7, "{done}");
    for name in ["box", "second", "bboxy450-remote"] {
        assert_eq!(row(name)["ok"], true, "{done}");
    }
    assert!(
        row("box")["result"].as_str().unwrap().ends_with("/work"),
        "{done}"
    );
    assert!(
        !row("second")["result"].as_str().unwrap().ends_with("/work"),
        "{done}"
    );
    for (name, word) in [
        ("nodir", "directory ~/absent does not exist"),
        ("app", "over ssh only"),
        ("half", "not an ssh destination"),
        (
            "unreachable.invalid",
            "cannot reach unreachable.invalid over ssh",
        ),
    ] {
        let failed = row(name);
        assert_eq!(failed["ok"], false, "{done}");
        let error = failed["error"].as_str().unwrap();
        assert!(
            error.contains(name) && error.contains(word),
            "{name}: {error}"
        );
    }
    let errors = &r["errors"];
    assert_eq!(errors["app"][0], "invalid_arguments", "{done}");
    assert_eq!(errors["gone"][0], "host_unavailable", "{done}");
    let gone = errors["gone"][1].as_str().unwrap();
    assert!(
        gone.contains("Nothing ran there") && gone.contains("app, box, half, nodir, second"),
        "an unreachable machine lists the ones that exist: {gone}"
    );
    assert_eq!(errors["option"][0], "invalid_arguments", "{done}");
    assert_eq!(errors["cwd"][0], "invalid_arguments", "{done}");
    let boom = errors["boom"].as_str().unwrap();
    assert!(
        boom.starts_with("box: boom() did not return") && boom.contains("ValueError: bad input 42"),
        "the remote traceback comes back under the machine's name: {boom}"
    );
    assert!(
        errors["lambda"].as_str().unwrap().contains("top-level def"),
        "{done}"
    );
    assert_eq!(r["nodir"][0], 96, "{done}");
    assert!(
        r["nodir"][1]
            .as_str()
            .unwrap()
            .contains("bboxy450-preflight: directory ~/absent"),
        "{done}"
    );
    assert_eq!(
        r["nodir"][2], "",
        "nothing ran in the wrong directory: {done}"
    );
    rig.close().await;
}

// `python_execute` `host` takes a machine name and starts in its directory;
// from inside that run `local` reaches back here; "local" is this machine; a
// machine that fails its checks says so before anything runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_whole_run_moves_to_a_named_machine_and_reaches_back_with_local() {
    let sshd = Sshd::start();
    sshd.machines();
    let rig = Rig::start().await;
    let home = sshd.home();
    let here = tempfile::tempdir().unwrap();
    std::fs::write(here.path().join("from-here.txt"), "carried\n").unwrap();
    let source = format!(
        "import os\nfs.write('landed.txt', local.fs.read({:?}))\nlocal.fs.write({:?}, sh('pwd').out)\n{{'cwd': os.getcwd(), 'here': sh('echo $SSH_CONNECTION').out.split()[:1], 'home': local.sh('echo $SSH_CONNECTION').out.strip(), 'local': local.sh('pwd').host, 'second': host('second').sh('echo $SSH_CONNECTION').out.split()[:1]}}",
        here.path().join("from-here.txt").display().to_string(),
        here.path().join("sent-back.txt").display().to_string(),
    );
    let moved = rig
        .call("python_execute", json!({"source": source, "host": "box"}))
        .await;
    assert_eq!(moved["status"], "completed", "{moved}");
    assert_eq!(
        moved["host"], "box",
        "the result says where it ran: {moved}"
    );
    let r = &moved["result"];
    let work = std::fs::canonicalize(home.join("work")).unwrap();
    assert_eq!(
        std::fs::canonicalize(r["cwd"].as_str().unwrap()).unwrap(),
        work,
        "{moved}"
    );
    assert_eq!(
        r["here"],
        json!(["127.0.0.1"]),
        "sh is the machine's: {moved}"
    );
    assert_eq!(r["home"], "", "local.sh ran here: {moved}");
    assert_eq!(r["local"], "local", "{moved}");
    assert_eq!(
        r["second"],
        json!(["127.0.0.1"]),
        "another machine, sent from here: {moved}"
    );
    assert_eq!(
        std::fs::read_to_string(work.join("landed.txt")).unwrap(),
        "carried\n"
    );
    assert_eq!(
        std::fs::canonicalize(
            std::fs::read_to_string(here.path().join("sent-back.txt"))
                .unwrap()
                .trim()
        )
        .unwrap(),
        work
    );
    let steps = moved["steps"].to_string();
    assert!(
        steps.contains("local: read ")
            && steps.contains("local: pwd")
            && steps.contains("second: echo"),
        "{moved}"
    );
    // "local" is this machine, said out loud.
    let stayed = rig
        .call(
            "python_execute",
            json!({"source": "import os\nos.environ.get('SSH_CONNECTION') or 'here'", "host": "local"}),
        )
        .await;
    assert_eq!(stayed["result"], "here", "{stayed}");
    assert!(stayed.get("host").is_none(), "{stayed}");
    // Checks that fail before the worker starts say what and where.
    let nodir = rig
        .call("python_execute", json!({"source": "1", "host": "nodir"}))
        .await;
    assert_eq!(nodir["status"], "failed", "{nodir}");
    assert_eq!(nodir["error"]["code"], "host_preflight", "{nodir}");
    assert_eq!(nodir["host"], "nodir", "{nodir}");
    assert_eq!(nodir["calls"], 0, "nothing ran: {nodir}");
    assert!(
        nodir["error"]["message"].as_str().unwrap().starts_with(
            "nodir: directory ~/absent does not exist on this machine. Nothing ran there"
        ),
        "{nodir}"
    );
    for (host, code, word) in [
        ("app", "invalid_arguments", "over ssh only"),
        ("half", "invalid_arguments", "not an ssh destination"),
        (
            "unreachable.invalid",
            "host_unavailable",
            "cannot reach unreachable.invalid over ssh",
        ),
    ] {
        let refused = rig
            .call("python_execute", json!({"source": "1", "host": host}))
            .await;
        assert_eq!(refused["error"]["code"], code, "{refused}");
        assert!(
            refused["error"]["message"].as_str().unwrap().contains(word),
            "{refused}"
        );
    }
    // A failure there names the machine.
    let failed = rig
        .call("python_execute", json!({"source": "1/0", "host": "box"}))
        .await;
    assert_eq!(failed["host"], "box", "{failed}");
    let orient = rig.call("python_execute_orient", json!({})).await;
    assert!(
        orient["bindings"]["hosts"]
            .as_array()
            .is_some_and(|rows| rows.len() >= 6),
        "{orient}"
    );
    assert!(
        orient["machines"].as_array().is_some_and(|rows| rows
            .iter()
            .any(|m| m["name"] == "box" && m["python"] == true)),
        "{orient}"
    );
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watched_store_tracks_revisions_and_fences_old_handles() {
    let rig = Rig::start().await;
    let first = rig
        .run(
            r#"
store["ci"] = {"a": 1, "b": 2}
w = watch(store, "ci", wake=False)
store["ci"] = {"b": 2, "a": 1}
assert await w.wait(.05) is None
store["ci"] = "B"
store["ci"] = {"a": 1, "b": 2}
assert await w.wait(1) == 2
assert w.value["a"] == 1
"#,
        )
        .await;
    assert_eq!(first["status"], "completed", "{first}");
    let next = rig
        .run(
            r#"
w = watch["ci"]
assert w.revision == 2
del store["ci"]
assert await w.wait(1) == 3
assert w.stop()
other = watch(store, "ci", wake=False)
assert not w.stop() and await w.wait(1) is None
store["ci"] = None
store.clear()
assert await other.wait(1) == 2
assert other.stop() and not watch.list()
samples = iter(["pending", "pending", "done"])
assert watch.sample("ci", lambda: next(samples), every=.1, until=lambda x: x == "done", wake=False) == "done"
assert watch["ci"].revision == 2
assert watch.stop("ci")
"#,
        )
        .await;
    assert_eq!(next["status"], "completed", "{next}");
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_change_uses_idle_wake_and_stop_retires_queued_work() {
    let (tx, mut inbox) = mpsc::channel(2);
    let rig = Rig::start_with_completion(
        tempfile::tempdir().unwrap(),
        SessionId::new(),
        true,
        Some(tx),
    )
    .await;
    let first = rig
        .run("watch(store, 'build')\nstore['build']='running'")
        .await;
    assert_eq!(first["status"], "completed", "{first}");
    let event = tokio::time::timeout(Duration::from_secs(5), inbox.recv())
        .await
        .unwrap()
        .unwrap();
    let admitted = event.admit(&[]).await.unwrap();
    let [crate::protocol::InputBlock::Text { text }] = admitted.blocks.as_slice() else {
        panic!()
    };
    assert!(
        text.contains("Python store changed") && text.contains("build"),
        "{text}"
    );
    admitted.settled.send(true).unwrap();
    let second = rig.run("store['build']='done'").await;
    assert_eq!(second["status"], "completed", "{second}");
    let event = tokio::time::timeout(Duration::from_secs(5), inbox.recv())
        .await
        .unwrap()
        .unwrap();
    let stop = rig.run("assert watch.stop('build')").await;
    assert_eq!(stop["status"], "completed", "{stop}");
    assert!(event.admit(&[]).await.is_none());
    rig.close().await;
}

// A plain def lasts one run. `@shared` keeps a function, by its source, for
// every later run of this session and of any other session beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_definitions_are_explicit_and_reach_another_session() {
    let rig = Rig::start().await;
    let first = rig
        .run(
            r#"
def local_only():
    return 1

@shared
def double(n: int = 2):
    """Twice n, summed with a module the body imports."""
    import math
    return int(math.fsum([n, n]))

shared["limits"] = {"jobs": 2}

def raised(kind, action):
    try:
        action()
    except kind as error:
        return str(error)

def undocumented():
    return 1

def outer():
    def inner():
        """Nested."""
    return inner

{
    "now": double(4),
    "no_doc": raised(ValueError, lambda: shared(undocumented)),
    "nested": raised(TypeError, lambda: shared(outer())),
    "reserved": raised(ValueError, lambda: shared.__setitem__("store", 1)),
}
"#,
        )
        .await;
    assert_eq!(first["status"], "completed", "{first}");
    let out = &first["emitted"][0];
    assert_eq!(out["now"], 8);
    assert!(
        out["no_doc"].as_str().unwrap().contains("docstring"),
        "{out}"
    );
    assert!(
        out["nested"].as_str().unwrap().contains("top-level"),
        "{out}"
    );
    assert!(
        out["reserved"].as_str().unwrap().contains("built-in"),
        "{out}"
    );
    let shared = rig._dir.path().join("python-shared");
    assert!(
        shared.join("double.json").is_file(),
        "kept beside the sessions"
    );
    // One definition that cannot compile must not stop any run.
    tokio::fs::write(
        shared.join("bad.json"),
        br#"{"kind":"function","name":"bad","source":"def bad(:\n"}"#,
    )
    .await
    .unwrap();
    let second = rig
        .run(
            r#"
watch(store, "ci", wake=False)
rows = shared.list()
{
    "local": "local_only" in globals(),
    "value": double(5),
    "doc": double.__doc__.strip(),
    "limits": shared["limits"],
    "source": shared.source("double"),
    "double": next(row for row in rows if row.name == "double"),
    "kinds": sorted([row.name, row.kind] for row in rows),
    "broken": sorted(shared.broken),
    "bad": "broken" in next(row for row in rows if row.name == "bad"),
}
"#,
        )
        .await;
    assert_eq!(second["status"], "completed", "{second}");
    let out = &second["emitted"][0];
    assert_eq!(out["local"], false, "an unmarked def stays in its run");
    assert_eq!(out["value"], 10);
    assert_eq!(
        out["doc"],
        "Twice n, summed with a module the body imports."
    );
    assert_eq!(out["limits"], json!({"jobs":2}));
    let source = out["source"].as_str().unwrap();
    assert!(
        source.starts_with("def double(n: int = 2):") && !source.contains("@shared"),
        "{source}"
    );
    assert_eq!(out["double"]["kind"], "function");
    assert_eq!(out["double"]["signature"], "double(n: int = 2)");
    assert_eq!(out["double"]["doc"], out["doc"]);
    assert_eq!(
        out["kinds"],
        json!([
            ["bad", "function"],
            ["ci", "watched"],
            ["double", "function"],
            ["limits", "variable"]
        ])
    );
    assert_eq!(out["broken"], json!(["bad"]));
    assert_eq!(out["bad"], true);

    // Another session: a new id and store over the same harness home.
    let Rig {
        _dir: dir,
        mut services,
        ..
    } = rig;
    services.cancel_and_join().await.unwrap();
    tokio::fs::remove_dir_all(dir.path().join("source"))
        .await
        .unwrap();
    let other = Rig::start_in(dir, SessionId::new(), false).await;
    let third = other
        .run(
            r#"
before = double(6)
@shared
def double(n):
    """Now three times n."""
    return n * 3
[before, store.keys(), [row.name for row in shared.list()]]
"#,
        )
        .await;
    assert_eq!(third["status"], "completed", "{third}");
    assert_eq!(
        third["emitted"][0],
        json!([12, [], ["bad", "double", "limits"]]),
        "the function crossed sessions; the store and its watches did not"
    );
    let fourth = other
        .run("value = double(2)\ndel shared['double']\ndel shared['bad']\n[value, 'double' in globals(), 'double' in shared]")
        .await;
    assert_eq!(fourth["emitted"][0], json!([6, false, false]), "{fourth}");
    let fifth = other
        .run("['double' in globals(), shared.broken, [row.name for row in shared.list()]]")
        .await;
    assert_eq!(
        fifth["emitted"][0],
        json!([false, {}, ["limits"]]),
        "{fifth}"
    );
    other.close().await;
}
