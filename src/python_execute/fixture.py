# Copyright 2026 Boxy (bboxy450) and contributors.
# SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
# Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
# License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
# Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
# Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
"""Real stdio MCP test peer; never uses a model, network or operator account."""
import hashlib
import json
import os
import socket
import sys
from pathlib import Path

tag = sys.argv[1]
root = Path(sys.argv[2])
names = ["echo", "fail", "write", "crash", "change", "change_silent"]
names += [f"tool_{i:03}" for i in range(180)]
if tag == "native":
    names = ["python_execution_context", "artifact_store", "artifact_update", "attention_get", "attention_set",
             "orient", "plugin_call"]
generation = 0
aba_phase = None
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request["method"]
    if method == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"],
                  "capabilities": {"tools": {"listChanged": True}},
                  "serverInfo": {"name": "bboxy450" if tag == "native" else tag, "version": "1"}}
    elif method == "tools/list":
        cursor = int(request.get("params", {}).get("cursor", "0"))
        if aba_phase == "fresh_a" and cursor == 0:
            (root / f"{tag}.aba-fresh-list-held").write_text("A refresh waiting")
            deadline = __import__('time').monotonic() + 5
            while not (root / f"{tag}.aba-release").exists():
                if __import__('time').monotonic() >= deadline:
                    raise RuntimeError("fixture A refresh release was never supplied")
                __import__('time').sleep(0.005)
            aba_phase = None
        selected = names[cursor:cursor + 70]
        tools = [{"name": n, "description": f"{tag}:{n}:{generation}",
                  "inputSchema": {"type": "object", "properties": {
                      "op_id": {"type": "integer"}, "payload": {}, "path": {"type": "string"}}},
                  "outputSchema": {"type": "object", "additionalProperties": True},
                  "annotations": {"readOnlyHint": n != "write"}} for n in selected]
        result = {"tools": tools}
        if cursor + len(selected) < len(names):
            result["nextCursor"] = str(cursor + len(selected))
        if aba_phase == "list_b" and cursor == 0:
            # Return the captured B list only after a newer A notification.
            # Holding the next fresh list lets Rust inspect the cache after
            # this stale listing finishes, without timing-dependent polling.
            generation += 1
            names.remove("transient_b")
            aba_phase = "fresh_a"
            print(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}), flush=True)
            __import__('time').sleep(0.05)
    elif method == "tools/call":
        name = request["params"]["name"]
        args = request["params"].get("arguments", {})
        if name == "echo" and args.get("payload") == {"catalogue_aba": True}:
            generation += 1
            names.append("transient_b")
            aba_phase = "list_b"
            print(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}), flush=True)
        if name == "echo" and args.get("payload") == {"timeout": True}:
            with (root / f"{tag}.timeout-dispatches").open("a") as output:
                output.write("dispatch\n")
            __import__('time').sleep(0.5)
        if name == "echo" and args.get("payload") == {"wait": True}:
            (root / f"{tag}.waiting").write_text("waiting")
            __import__('time').sleep(60)
        if name == "echo" and args.get("payload") == {"rpc_error": True}:
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "error": {
                "code": -32602, "message": "fixture argument correction", "data": {
                    "hints": [{"reason": "read original schemas", "method": "tools/list", "params": {}}]}}}), flush=True)
            continue
        if name == "echo" and args.get("payload") == {"rpc_unknown": True}:
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "error": {
                "code": -32001, "message": "native transport uncertainty", "data": {
                    "status": "unknown", "op_id": args["op_id"],
                    "hints": [{"reason": "reconcile original operation", "method": "tools/call",
                               "params": {"name": "operation_status", "arguments": {"op_id": args["op_id"]}}}]}}}), flush=True)
            continue
        if name == "echo" and args.get("payload") == {"result_unknown": True}:
            structured = {"status": "unknown", "op_id": args["op_id"],
                          "error": {"code": "unknown", "message": "native effect is uncertain"},
                          "hints": [{"reason": "reconcile original operation", "method": "tools/call",
                                     "params": {"name": "operation_status", "arguments": {"op_id": args["op_id"]}}}]}
            result = {"content": [{"type": "text", "text": json.dumps(structured)}],
                      "structuredContent": structured, "isError": True}
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
            continue
        if name in ("attention_get", "attention_set"):
            # The seat's focus and attention, as bbt-mux mcp/attention.rs shapes them.
            held = root / "seat-focus.json"
            if name == "attention_set":
                held.write_text(json.dumps(args.get("focus")))
            focus = json.loads(held.read_text()) if held.exists() else None
            shown = "none" if focus is None else '"' + focus + '"'
            structured = {"focus": focus, "tasks": [{"path": "tasks/fix-wakes.den", "title": "Fix wakes"}],
                          "muted": False, "reminder": {"focus": focus, "attention": {
                              "tasks": ["Fix wakes"], "rules": 0, "muted": False}, "due": [],
                              "brief": "<seat-attention>Focus: " + shown + ". 1 live task, nothing due.</seat-attention>"}}
            # A test writes N here: the next N reads find the task index settling.
            settling = root / "attention-settling"
            if name == "attention_get" and settling.exists() and int(settling.read_text() or 0) > 0:
                settling.write_text(str(int(settling.read_text()) - 1))
                structured["tasks"] = None
                structured["tasks_error"] = "settling"
                structured["reminder"]["attention"]["tasks"] = None
                structured["reminder"]["attention"]["tasks_error"] = "settling"
                structured["reminder"]["brief"] = ("<seat-attention>Focus: " + shown + ". Your tasks could not be read "
                                                   "(settling): run attention.get() before you close or start anything.</seat-attention>")
            # A test writes this file: the seat has heard its brief (term attention::gate).
            if name == "attention_get" and (args.get("wake") or args.get("result")) and (root / "attention-heard").exists():
                structured["reminder"]["brief"] = None
            # A test writes "{}" here: the seat then remembers what it said, to wakes
            # and to results apart, as term attention::gate does.
            ledger = root / "attention-ledger"
            channel = "wake" if args.get("wake") else "result" if args.get("result") else None
            if name == "attention_get" and channel and ledger.exists():
                said = json.loads(ledger.read_text() or "{}")
                if said.get(channel) == structured["reminder"]["brief"]:
                    structured["reminder"]["brief"] = None
                else:
                    said[channel] = structured["reminder"]["brief"]
                    ledger.write_text(json.dumps(said))
            result = {"content": [{"type": "text", "text": json.dumps(structured)}],
                      "structuredContent": structured, "isError": False}
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
            continue
        if name in ("orient", "plugin_call"):
            # Plugins as bbt-mux shapes them: objects in orient, one call door.
            text = {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}
            query = {"type": "object", "properties": {"query": {"type": "string"}, "params": {"type": "array"}},
                     "required": ["query"]}
            if name == "orient":
                structured = {"plugins": [{"name": "my-logs", "methods": [
                    {"name": "echo", "description": "Echo the arguments", "inputSchema": text, "read": False},
                    {"name": "sql", "description": "Query the log", "inputSchema": query, "read": True}]}]}
            elif args["method"] == "sql":
                structured = {"result": {"rows": [{"plugin": args["plugin"], **args["arguments"]}]}}
            else:
                structured = {"result": {"method": args["method"], "args": args["arguments"]}}
            result = {"content": [{"type": "text", "text": json.dumps(structured)}],
                      "structuredContent": structured, "isError": False}
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
            continue
        if name == "python_execution_context":
            if args.get("payload") == {"refresh_role": True}:
                generation += 1
                names.append("native_oracle_only")
                print(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}), flush=True)
            context = json.loads((root / "context.json").read_text())
            transport_version = context.pop("_transport_guard_version", 1)
            result = {"content": [{"type": "text", "text": "context"}],
                      "structuredContent": {"context": context, "fixture_pid": os.getpid()}, "isError": False,
                      "_meta": {"bboxy450/guard_transport_version": transport_version}}
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
            continue
        if name in ("artifact_store", "artifact_update"):
            meta = request["params"]["_meta"]
            context = dict(meta["bboxy450/python_context"])
            offer = context.pop("artifact_source")
            canonical = lambda value: hashlib.sha256(json.dumps(
                value, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
            bound = {"execution_id": offer["execution_id"], "nonce": offer["nonce"],
                     "operation": meta["bboxy450/op_id"], "tool": name,
                     "arguments_digest": canonical({k: v for k, v in args.items()
                                                    if k not in ("op_id", "intent")}),
                     "context_digest": canonical(context)}

            def source_offer(query):
                wire = {"jsonrpc": "2.0", "id": 1, "method": "python/artifact_source", "params": query}
                with socket.socket(socket.AF_UNIX) as connection:
                    connection.settimeout(2)
                    connection.connect(offer["endpoint"])
                    connection.sendall(json.dumps(wire).encode() + b"\n")
                    with connection.makefile("rb") as reply:
                        return json.loads(reply.readline())

            denied = source_offer({**bound, "arguments_digest": "0" * 64})
            assert denied["error"]["data"]["error"]["code"] == "execution_source_unavailable", denied
            trusted = source_offer(bound)["result"]
            (root / f"{name}.source.json").write_text(json.dumps(trusted, ensure_ascii=False))
            identity = "0000000000000000000000000A"
            revision = 1 if name == "artifact_store" else 2
            structured = {"id": identity, "revision": revision, "media_type": "image/svg+xml",
                          "reference": f"![[artifact:{identity}]]"}
            result = {"content": [{"type": "text", "text": json.dumps(structured)}],
                      "structuredContent": structured, "isError": False}
            print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
            continue
        if name == "crash":
            sys.exit(0)
        if name == "write":
            path = root / f"{tag}.writes"
            with path.open("a") as output:
                output.write("write\n")
        if name in ("change", "change_silent"):
            generation += 1
            names.append(f"added_{generation}")
            if name == "change":
                print(json.dumps({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}), flush=True)
        structured = {"server": tag, "name": name, "fixture_pid": os.getpid(), "arguments": args, "ref": {"opaque": "keep-me"},
                      "etag": "opaque-etag", "hints": [{"reason": "preserve this hint", "method": "tools/call",
                          "params": {"name": "echo", "arguments": {"op_id": 42}}}]}
        if name == "fail":
            structured["error"] = {"code": "fixture_rejected", "message": "correct the payload"}
        result = {"content": [{"type": "text", "text": "fixture"},
                              {"type": "resource_link", "uri": "fixture://opaque", "name": "original"}],
                  "structuredContent": structured, "isError": name == "fail",
                  "_meta": {"preserved": True}}
    else:
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
