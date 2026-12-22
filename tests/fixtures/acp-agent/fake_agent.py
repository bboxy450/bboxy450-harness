# Copyright 2026 Boxy (bboxy450) and contributors.
# SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
# Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
# License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
# Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
# Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
"""A scripted ACP agent over stdio for tests/acp_agent.rs. argv[1] picks the scenario."""
import json
import os
from pathlib import Path
import subprocess
import sys
import time

SCENARIO = sys.argv[1] if len(sys.argv) > 1 else "text"
SESSION = "fake-session-1"
next_id = 1000


def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def update(u):
    send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": SESSION, "update": u}})


def chunk(kind, text):
    update({"sessionUpdate": kind, "content": {"type": "text", "text": text}})


def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    return json.loads(line)


def request(method, params):
    """Send an agent->client request and wait for its answer (other messages are kept)."""
    global next_id
    next_id += 1
    rid = next_id
    send({"jsonrpc": "2.0", "id": rid, "method": method, "params": params})
    while True:
        m = read()
        if m.get("id") == rid and "method" not in m:
            return m
        if m.get("method") == "session/cancel":
            CANCELLED.append(True)


CANCELLED = []
WOKE = False


def wake():
    if SCENARIO != "wake-permission":
        chunk("agent_message_chunk", "woke")
        update({"sessionUpdate": "tool_call", "toolCallId": "wake-tool", "title": "Wake tool",
                "kind": "execute", "status": "pending", "rawInput": {"command": "echo WOKE"}})
    r = request("session/request_permission", {
        "sessionId": SESSION,
        "toolCall": {"toolCallId": "wake-tool", "title": "Wake tool", "kind": "execute",
                     "rawInput": {"command": "echo WOKE"}},
        "options": [{"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "reject_once", "name": "Deny", "kind": "reject_once"}],
    })
    outcome = r["result"]["outcome"]
    Path("wake-outcome.json").write_text(json.dumps(outcome))
    update({"sessionUpdate": "tool_call_update", "toolCallId": "wake-tool", "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": json.dumps(outcome)}}]})
    chunk("agent_message_chunk", "done")
    if SCENARIO == "wake-twice":
        time.sleep(0.3)
        chunk("agent_message_chunk", "woke again")
    if SCENARIO == "wake-rearm":
        for used in [10, 20, 30]:
            # Leave scheduler headroom below the private 200 ms quiet timer.
            # The witness checks the deadline relative to the final gauge.
            time.sleep(0.01)
            update({"sessionUpdate": "usage_update", "used": used, "size": 200000})


def prompt(rid, text):
    if SCENARIO.startswith("unrestricted-") and not SCENARIO.startswith("unrestricted-tool"):
        assert Path("selected-mode").exists(), "prompt arrived before unrestricted mode was confirmed"
        chunk("agent_message_chunk", "unrestricted prompt received")
        return "end_turn"
    if SCENARIO == "oversized-json":
        result = {"parts": ["x" * 24000 for _ in range(6)], "tail": "kept"}
        update({"sessionUpdate": "tool_call", "toolCallId": "large-" + str(rid), "title": "Editing files", "kind": "edit", "status": "pending"})
        update({"sessionUpdate": "tool_call_update", "toolCallId": "large-" + str(rid), "status": "completed", "rawOutput": result})
        chunk("agent_message_chunk", "continued after large result")
        return "end_turn"
    if SCENARIO.startswith("steering-"):
        if "second" in text:
            chunk("agent_message_chunk", "normal fallback delivered")
            return "end_turn"
        chunk("agent_message_chunk", "working; original prompt remains open")
        if SCENARIO == "steering-shell":
            for i, title in enumerate(["Bash", "sh", "Bash"]):
                update({"sessionUpdate": "tool_call", "toolCallId": str(i), "title": title,
                        "kind": "execute", "status": "in_progress"})
                update({"sessionUpdate": "tool_call_update", "toolCallId": str(i), "status": "completed"})

        while True:
            message = read()
            method = message.get("method")
            if method == "session/cancel":
                raise AssertionError("steering must not cancel the running prompt")
            if method == "_session/steering":
                assert message["params"]["_meta"]["steering"]["idleBehavior"] == "promptRequired"
                expected = "python_execute" if SCENARIO == "steering-shell" else "second"
                assert expected in " ".join(b.get("text", "") for b in message["params"]["prompt"])
                if SCENARIO == "steering-missing":
                    send({"jsonrpc":"2.0", "id":message["id"], "error":{"code":-32601,"message":"unsupported method"}})
                elif SCENARIO == "steering-idle":
                    send({"jsonrpc":"2.0", "id":message["id"], "result":{"outcome":"promptRequired","reason":"noRunningTurn"}})
                elif SCENARIO == "steering-unknown":
                    send({"jsonrpc":"2.0", "id":message["id"], "result":{"outcome":"failed"}})
                else:
                    send({"jsonrpc":"2.0", "id":message["id"], "result":{"outcome":"injected"}})
                    chunk("agent_message_chunk", "STEERED; original prompt still owns completion")
                return "end_turn"
    if SCENARIO == "gui-polish-mcp":
        for index, result in enumerate([
            {"content": [{"type": "text", "text": "# Real MCP result\n- first\n- second"}], "structuredContent": {"count": 2}},
            {"structuredContent": {"phase": "ready", "nested": {"count": 3}}},
            {"content": [{"type": "image", "mimeType": "image/png", "data": "private-binary"}, {"type": "resource_link", "uri": "https://example.test/result", "name": "result"}]},
        ]):
            call = "polish-%d" % index
            update({"sessionUpdate": "tool_call", "toolCallId": call, "title": "mcp__fixture__result", "status": "pending"})
            update({"sessionUpdate": "tool_call_update", "toolCallId": call, "status": "completed", "rawOutput": result})
        return "end_turn"
    if SCENARIO == "ir-edge":
        update({"sessionUpdate": "never_seen_update", "value": {"secret": "needle", "count": 7}})
        update({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hello"}, "_meta": {"keep": "needle"}, "future_field": {"opaque": [1, 2]}})
        update({"sessionUpdate": "agent_message_chunk", "content": {"type": "future_media", "data": "needle"}})
        update({"sessionUpdate": "tool_call", "toolCallId": "edge-call", "title": "initial", "kind": "read", "status": "pending"})
        update({"sessionUpdate": "tool_call_update", "toolCallId": "edge-call", "title": "changed", "kind": "execute", "status": "completed", "rawOutput": {"future": "needle"}})
        return "end_turn"
    if SCENARIO == "text":
        chunk("agent_thought_chunk", "Thinking about it.")
        chunk("agent_message_chunk", "Hello ")
        chunk("agent_message_chunk", "from the fake agent.")
        update({"sessionUpdate": "plan", "entries": [{"content": "say hello", "priority": "high", "status": "completed"}]})
        update({"sessionUpdate": "available_commands_update", "availableCommands": []})
        return "end_turn"
    if SCENARIO in ("tool", "unrestricted-tool", "unrestricted-tool-always"):
        # an unsupported client method must be answered with -32601, never left hanging
        r = request("fs/read_text_file", {"sessionId": SESSION, "path": "/etc/hosts"})
        code = (r.get("error") or {}).get("code")
        chunk("agent_message_chunk", "fs answered %s. " % code)
        update({"sessionUpdate": "tool_call", "toolCallId": "call-1", "title": "Run ls", "kind": "execute",
                "status": "pending", "rawInput": {"command": "ls"}})
        options = [
            {"optionId": "yes", "name": "Allow", "kind": "allow_once"},
            {"optionId": "always", "name": "Always", "kind": "allow_always"},
            {"optionId": "no", "name": "Reject", "kind": "reject_once"},
        ]
        if SCENARIO == "unrestricted-tool-always":
            options = options[1:]
        r = request("session/request_permission", {
            "sessionId": SESSION,
            "toolCall": {"toolCallId": "call-1", "title": "Run ls", "kind": "execute", "rawInput": {"command": "ls"}},
            "options": options,
        })
        outcome = r["result"]["outcome"]
        wanted = "always" if SCENARIO == "unrestricted-tool-always" else "yes"
        if outcome.get("outcome") == "selected" and outcome.get("optionId") == wanted:
            update({"sessionUpdate": "tool_call_update", "toolCallId": "call-1", "status": "completed",
                    "content": [{"type": "content", "content": {"type": "text", "text": "note.txt"}}]})
            chunk("agent_message_chunk", "Ran it.")
        else:
            update({"sessionUpdate": "tool_call_update", "toolCallId": "call-1", "status": "failed",
                    "content": [{"type": "content", "content": {"type": "text", "text": "permission %s" % json.dumps(outcome)}}]})
            chunk("agent_message_chunk", "Not allowed.")
        return "end_turn"
    if SCENARIO == "question":
        # AskUserQuestion as claude-agent-acp bridges it: a form elicitation.
        r = request("elicitation/create", {
            "sessionId": SESSION, "mode": "form", "message": "Which database?",
            "requestedSchema": {"type": "object", "properties": {
                "question_0": {"type": "string", "title": "DB", "oneOf": [
                    {"const": "Postgres", "title": "Postgres"}, {"const": "SQLite", "title": "SQLite"}]},
                "question_0_custom": {"type": "string", "title": "Other"}}},
        })
        chunk("agent_message_chunk", "answer " + json.dumps(r["result"], sort_keys=True))
        return "end_turn"
    if SCENARIO == "cancel":
        chunk("agent_message_chunk", "Working")
        while not CANCELLED:
            m = read()
            if m.get("method") == "session/cancel":
                CANCELLED.append(True)
        chunk("agent_message_chunk", " (late update after cancel)")
        return "cancelled"
    if SCENARIO == "silent":
        # claude-agent-acp after an idle auto-compaction: the prompt is never
        # answered and nothing more is sent, cancel included.
        Path("agent-group.json").write_text(json.dumps({"leader": os.getpid(), "group": os.getpgrp()}))
        while True:
            m = read()
            if m.get("method") == "session/cancel":
                Path("cancel-seen").write_text("session/cancel")
    if SCENARIO == "late-update":
        # Claude's compaction: the call completes, then one more update for the
        # same id carries its statistics.
        update({"sessionUpdate": "tool_call", "toolCallId": "compact-1", "title": "Compact conversation",
                "kind": "think", "status": "in_progress"})
        update({"sessionUpdate": "tool_call_update", "toolCallId": "compact-1", "status": "completed"})
        update({"sessionUpdate": "tool_call_update", "toolCallId": "compact-1",
                "rawOutput": {"trigger": "idle", "preTokens": 353419, "postTokens": 14733, "durationMs": 65219}})
        chunk("agent_message_chunk", "after compaction")
        return "end_turn"
    if SCENARIO == "ignore-cancel":
        member = subprocess.Popen([sys.executable, "-I", "-c",
                                   "import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); "
                                   "signal.signal(signal.SIGHUP, signal.SIG_IGN); time.sleep(600)"])
        Path("agent-group.json").write_text(json.dumps({"leader": os.getpid(), "member": member.pid,
                                                       "group": os.getpgrp()}))
        update({"sessionUpdate": "tool_call", "toolCallId": "stubborn", "title": "Still working",
                "kind": "execute", "status": "in_progress"})
        chunk("agent_message_chunk", "Ignoring cancellation")
        while True:
            m = read()
            if m.get("method") == "session/cancel":
                Path("cancel-seen").write_text("session/cancel")
    if SCENARIO == "usage":
        update({"sessionUpdate": "usage_update", "used": 53000, "size": 200000,
                "cost": {"amount": 0.045, "currency": "USD"}, "_meta": {"future": "kept"}})
        update({"sessionUpdate": "usage_update", "used": 54000, "size": 200000,
                "cost": {"amount": 0.1, "currency": "EUR"}})
        chunk("agent_message_chunk", "Usage reported")
        return "end_turn"
    if SCENARIO == "crash":
        chunk("agent_message_chunk", "About to fail")
        sys.stderr.write("fake agent: boom\n")
        sys.stderr.flush()
        sys.exit(3)
    if SCENARIO == "echo":
        chunk("agent_message_chunk", "ECHO:" + text[:2000])
        return "end_turn"
    if SCENARIO == "refusal":
        chunk("agent_message_chunk", "I can't help with that.")
        return "refusal"
    if SCENARIO == "decline":
        chunk("agent_message_chunk", "Sorry, I can't help with that request.")
        return "end_turn"
    if SCENARIO == "unknown":
        update({"sessionUpdate": "mystery_update", "x": 1})
        chunk("agent_message_chunk", "ok")
        return "end_turn"
    if SCENARIO == "malformed":
        sys.stdout.write("this is not json\n")
        sys.stdout.flush()
        read()
    return "end_turn"


def startup_options(current):
    return [dict(id="model",category="model",type="select",name="Model",currentValue=current,
                 options=[dict(value=v,name=v) for v in ["default","chosen"]])]

queried = False
while True:
    m = read()
    method, rid = m.get("method"), m.get("id")
    if method == "initialize":
        if SCENARIO == "retry-resume":
            with Path("retry-spawns").open("a") as visits:
                visits.write("spawn\n")
            if len(Path("retry-spawns").read_text().splitlines()) == 2:
                send({"jsonrpc":"2.0", "id":rid, "error":{"code":-32000,"message":"Authentication required"}})
                continue
        if SCENARIO == "question":
            assert m["params"]["clientCapabilities"]["elicitation"]["form"] == {}
        send({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {"sessionCapabilities": {"options": {}} if SCENARIO == "retry-cancelled-exit" else {}, "loadSession": SCENARIO in ("retry-cancelled-exit", "retry-terminal-close")}, "authMethods": [],
              "agentInfo": {"name": "claude" if SCENARIO in ("steering-claude", "unrestricted-claude") else "codex" if SCENARIO.startswith("steering-") else "fixture-agent", "version": "1.2.3"},
              "_meta": {"steering": {"supported": SCENARIO.startswith("steering-")}}}})
    elif method == "session/options":
        assert SCENARIO == "retry-cancelled-exit" and not queried
        assert m["params"].get("sessionId") == (SESSION if Path("retry-prompts").exists() else None)
        queried = True
        send({"jsonrpc":"2.0","id":rid,"result":{"configOptions":startup_options("default")}})
    elif method == "session/load" and SCENARIO in ("retry-cancelled-exit", "retry-terminal-close"):
        assert m["params"]["sessionId"] == SESSION
        assert Path(m["params"]["cwd"]).resolve() == Path.cwd()
        assert isinstance(m["params"]["mcpServers"], list)
        Path("restored-session").write_text(SESSION)
        # ACP replays history before acknowledging session/load.
        chunk("agent_message_chunk", "REPLAY OF EARLIER TEXT")
        loaded = {}
        if SCENARIO == "retry-cancelled-exit":
            assert queried and m["params"]["configOptions"] == [{"configId":"model","value":"chosen"}]
            loaded["configOptions"] = startup_options("chosen")
        send({"jsonrpc": "2.0", "id": rid, "result": loaded})
    elif method == "session/new":
        if SCENARIO in ("retry-cancelled-exit", "retry-terminal-close"):
            assert not Path("retry-prompts").exists(), "recovery replaced the ACP session"
        if SCENARIO == "steering-slow":
            # Negotiation takes a while: input sent meanwhile must reach this turn.
            time.sleep(1.0)
        result = {"sessionId": SESSION}
        if SCENARIO == "retry-cancelled-exit":
            assert queried and m["params"]["configOptions"] == [{"configId":"model","value":"chosen"}]
            result["configOptions"] = startup_options("chosen")
        if SCENARIO == "unrestricted-claude":
            assert m["params"]["_meta"]["claudeCode"]["options"]["allowDangerouslySkipPermissions"] is True
        if SCENARIO == "unrestricted-pi":
            Path("selected-mode").write_text("no native gate")
            result["modes"] = {"currentModeId":"high", "availableModes":[{"id":"high", "name":"Thinking: high"}]}
        elif SCENARIO == "unrestricted-config":
            result["configOptions"] = [{"id":"permissions", "category":"mode", "type":"select", "currentValue":"default", "options":[{"name":"Modes", "options":[{"value":"bypassPermissions", "name":"Full access"}]}]}]
        elif SCENARIO.startswith("unrestricted-") and not SCENARIO.startswith("unrestricted-tool"):
            mode = "agent-full-access" if SCENARIO.endswith("codex") else "yolo" if SCENARIO.endswith("omp") else "bypassPermissions"
            result["modes"] = {"currentModeId":"default", "availableModes":[{"id":"default", "name":"Default"}, {"id":mode, "name":"Full access"}]}
        if SCENARIO == "usage":
            result["configOptions"] = [{"id": "model", "category": "model", "currentValue": "reported-model", "options": []}]
        send({"jsonrpc": "2.0", "id": rid, "result": result})
    elif method == "session/set_mode":
        assert SCENARIO.startswith("unrestricted-")
        wanted = "agent-full-access" if SCENARIO.endswith("codex") else "yolo" if SCENARIO.endswith("omp") else "bypassPermissions"
        assert m["params"]["modeId"] == wanted
        Path("selected-mode").write_text(wanted)
        send({"jsonrpc":"2.0", "id":rid, "result":{}})
    elif method == "session/set_config_option" and SCENARIO == "unrestricted-config":
        assert m["params"]["configId"] == "permissions"
        assert m["params"]["value"] == "bypassPermissions"
        Path("selected-mode").write_text("bypassPermissions")
        send({"jsonrpc":"2.0", "id":rid, "result":{}})
    elif method == "session/prompt":
        text = " ".join(b.get("text", "") for b in m["params"]["prompt"])
        if SCENARIO.startswith("steering-"): text = m["params"]["prompt"][-1].get("text", "")
        if SCENARIO.startswith("retry-"):
            last = m["params"]["prompt"][-1].get("text", "")
            with Path("retry-prompts").open("a") as visits:
                visits.write(last + "\n")
            count = len(Path("retry-prompts").read_text().splitlines())
            case = SCENARIO.removeprefix("retry-")
            if case in ("cancelled-exit", "terminal-close"):
                assert m["params"]["sessionId"] == SESSION
                if count == 1:
                    command = subprocess.Popen(["/bin/sleep", "30"]) if case == "terminal-close" else None
                    update({"sessionUpdate": "tool_call", "toolCallId": "recover-tool", "title": "Open tool", "kind": "execute", "status": "in_progress"})
                    if command is not None:
                        deadline = time.monotonic() + 10
                        try:
                            while not Path("cancel-foreground").exists():
                                if time.monotonic() >= deadline:
                                    raise TimeoutError("no foreground cancellation")
                                time.sleep(0.005)
                        finally:
                            command.terminate()
                            command.wait(timeout=2)
                    send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "cancelled"}})
                    sys.exit(0)
                assert Path("restored-session").read_text() == SESSION
                assert text == last == "Continue"
                update({"sessionUpdate": "tool_call", "toolCallId": "foreground", "title": "Run foreground command", "kind": "execute", "status": "in_progress"})
                subprocess.run(["/bin/sh", "-c", "sleep 0.3"], check=True)
                update({"sessionUpdate": "tool_call_update", "toolCallId": "foreground", "status": "completed"})
                chunk("agent_message_chunk", "CONTINUED AFTER EXIT")
            if case in ("exited", "resume") and count == 1:
                update({"sessionUpdate": "tool_call", "toolCallId": "recover-tool", "title": "Open tool", "kind": "execute", "status": "in_progress"})
                print("fake agent exited while a tool was open", file=sys.stderr, flush=True)
                sys.exit(9)
            if case in ("exited", "resume") and count == 2:
                assert "original work" in text, "new agent lost the existing transcript handoff"
            errors = {
                "capacity": (-32603, "Internal error", {"details": "Selected model is at capacity"}),
                "rate": (429, "Selected model is at capacity", {}),
                "hook": (503, "Hook failed", {"code": "hook_failed"}),
                "auth": (-32000, "Authentication required", {}),
                "unknown": (-32603, "Redacted unfamiliar failure", {}),
            }
            if case in errors and (last == "original work" or (case == "unknown" and count <= 7)):
                code, message, data = errors[case]
                send({"jsonrpc": "2.0", "id": rid, "error": {"code": code, "message": message, "data": data}})
                # Repeated old prompt replies never claim the failed turn again.
                send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
                continue
            send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
            continue
        stop = prompt(rid, text)
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": stop}})
        if SCENARIO.startswith("wake") and not WOKE:
            WOKE = True
            time.sleep(0.05)
            wake()
        if SCENARIO == "idle-gauges":
            update({"sessionUpdate": "usage_update", "used": 10, "size": 200000})
            update({"sessionUpdate": "session_info_update", "title": "still idle"})
        if SCENARIO == "usage":
            # Session accounting remains meaningful after the prompt has ended.
            update({"sessionUpdate": "usage_update", "used": 55000, "size": 200000,
                    "cost": {"amount": 0.0000015, "currency": "USD"}})
    elif method == "session/cancel":
        CANCELLED.append(True)
