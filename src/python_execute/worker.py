# Copyright 2026 Boxy (bboxy450) and contributors.
# SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
# Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
# License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
# Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
# Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
"""Private CPython worker. Control RPC never shares user stdout/stderr."""
import ast
import asyncio
import base64
import fcntl
import inspect
import json
import linecache
import os
import re
import select
import shlex
import shutil
import socket
import sqlite3
import struct
import sys
import tempfile
import time
import urllib.parse
import zlib
import traceback

_launch = json.loads(sys.stdin.readline())
_address = _launch["socket"]
_execution = _launch["execution_id"]
_secret = _launch["callback_token"]
_max_frame = 8 * 1024 * 1024
_UNSET = object()
# A remote run (python_execute host=...) arrived over ssh. It owns its process
# group; when the local ssh goes away its stdin closes and the group goes too.
_remote = _launch.get("remote")
if _remote:
    import signal
    import threading
    try:
        os.setpgid(0, 0)
    except OSError:
        pass  # already a session leader, so already its own group

    def _orphan_guard():
        try:
            sys.stdin.read()
        finally:
            os.killpg(0, signal.SIGKILL)

    threading.Thread(target=_orphan_guard, daemon=True).start()
    __import__("atexit").register(lambda: os.path.exists(_address) and os.unlink(_address))


class ToolError(RuntimeError):
    def __init__(self, result):
        self.result = result
        data = result.get("structuredContent", result)
        self.code = data.get("error", {}).get("code", "tool_error")
        self.message = data.get("error", {}).get("message", str(self.code))
        detail = data.get("error", {})
        nested = detail.get("data")
        self.unknown = (detail.get("unknown", False) or data.get("status") == "unknown"
                        or (isinstance(nested, dict) and nested.get("status") == "unknown"))
        self.hints = data.get("hints", [])
        self.request_op_id = result.get("request_op_id")
        self.server, self.tool = result.get("server"), result.get("tool")
        super().__init__(json.dumps(result, ensure_ascii=False))

    def __str__(self):
        where = ".".join(part for part in (self.server, self.tool) if part)
        said = f"{where + ': ' if where else ''}{self.code}: {self.message}"
        for hint in self.hints[:3]:
            if isinstance(hint, dict) and hint.get("reason"):
                said += f"\n  hint: {hint['reason']}"
        return said + "\n  (error.result holds the server's full reply)"


class Object(dict):
    """Attribute convenience without changing the underlying JSON fields."""
    def __getattr__(self, name):
        try:
            return self[name]
        except KeyError:
            raise AttributeError(name) from None


def _objects(value):
    if isinstance(value, dict):
        return Object({k: _objects(v) for k, v in value.items()})
    if isinstance(value, list):
        return [_objects(v) for v in value]
    return value


class _Ready:
    """A finished result that `await` also accepts, so a forgotten or an extra
    `await` are both fine: `r = bboxy.orient()` and `r = await bboxy.orient()`."""
    def __await__(self):
        return self
        yield


class Data(Object, _Ready):
    # asyncio.gather keys its arguments in a dict: a ready result passed to it
    # must hash (by identity, as a coroutine does).
    __hash__ = object.__hash__


class Rows(list, _Ready):
    __hash__ = object.__hash__


class Text(str, _Ready):
    pass


def _ready(value):
    value = _objects(value)
    if isinstance(value, dict):
        return Data(value)
    if isinstance(value, list):
        return Rows(value)
    return Text(value if isinstance(value, str) else json.dumps(value))


def _here(method, arguments):
    """A remote run's commands run where it runs, in its process group, with
    the result shape the local runtime returns."""
    if method == "available":
        return {"name": arguments["name"], "path": shutil.which(arguments["name"])}
    import subprocess
    raw = arguments.get("input_base64")
    timeout = arguments.get("timeout_ms")
    try:
        done = subprocess.run(arguments["argv"], cwd=arguments.get("cwd"), capture_output=True,
                              input=base64.b64decode(raw) if raw else b"",
                              timeout=timeout / 1000 if timeout else None)
        code, out, err = done.returncode, done.stdout, done.stderr
    except subprocess.TimeoutExpired as late:
        code, out, err = -9, late.stdout or b"", late.stderr or b""
    except OSError as error:
        code, out, err = 127, b"", str(error).encode()
    return {"process_id": None, "cwd": arguments.get("cwd"), "host": _remote,
            "exit_code": code if code >= 0 else None, "signal": -code if code < 0 else None,
            "stdout": out.decode(errors="replace"), "stderr": err.decode(errors="replace"),
            "stdout_base64": base64.b64encode(out).decode(), "stderr_base64": base64.b64encode(err).decode()}


def _rpc_sync(method, arguments):
    # In a remote run, a command with no host runs where the run is. One that
    # names a machine ("local" included) goes home and is sent from there.
    if _remote and method in ("command", "available") and arguments.get("host") is None:
        return _here(method, arguments)
    request = {"jsonrpc": "2.0", "id": 1, "method": "python/callback", "params": {
        "execution_id": _execution, "token": _secret,
        "method": method, "arguments": arguments,
    }}
    data = json.dumps(request, ensure_ascii=False).encode() + b"\n"
    if len(data) > _max_frame:
        raise ValueError("python callback request exceeds 8 MiB")
    with socket.socket(socket.AF_UNIX) as connection:
        connection.connect(_address)
        connection.sendall(data)
        with connection.makefile("rb") as reader:
            data = reader.readline(_max_frame + 1)
    if len(data) > _max_frame:
        raise ValueError("python callback response exceeds 8 MiB")
    reply = json.loads(data)
    if "error" in reply:
        raise ToolError(reply["error"].get("data", reply["error"]))
    return _objects(reply["result"])


async def _rpc(method, arguments):
    return await asyncio.to_thread(_rpc_sync, method, arguments)


class MCP:
    _catalogue = {}

    def servers(self):
        """The MCP servers of this session. `await` is optional."""
        return _ready(_rpc_sync("servers", {}))

    def _all(self, server):
        """Every tool definition of one server, read once per run."""
        if server not in self._catalogue:
            found, cursor = [], None
            while True:
                page = self.tools(server, cursor)
                found.extend(page["tools"])
                cursor = page.get("next_cursor")
                if not cursor:
                    break
            self._catalogue[server] = found
        return self._catalogue[server]

    def search(self, query, *, server=None, limit=8):
        """Find tools by words in their name or description, best first.

        Each match is `{server, name, signature, description}`; call it as
        `await tools.<server>.<name>(...)`.
        """
        words = [word for word in query.lower().replace("_", " ").split() if word]
        names = [server] if server else [item["name"] for item in self.servers() if item.get("ready")]
        scored = []
        for name in names:
            for tool in self._all(name):
                title = tool["name"].lower().replace("_", " ")
                text = f"{title} {tool.get('description', '').lower()}"
                score = sum(3 * (word in title) + (word in text) for word in words)
                if score:
                    scored.append((-score, name, tool["name"], tool))
        scored.sort(key=lambda row: row[:3])
        return Rows([Object({"server": name, "name": tool["name"], "signature": _signature(tool),
                             "description": tool.get("description", "")})
                     for _, name, _, tool in scored[:limit]])

    def __getattr__(self, server):
        """`tools.<server>` is that server's tools as functions."""
        if server.startswith("_"):
            raise AttributeError(server)
        return Server(server)

    def tools(self, server, cursor=None):
        """One page of a server's tool definitions. `await` is optional."""
        return _ready(_rpc_sync("tools", {"server": server, "cursor": cursor}))

    async def call(self, server, tool, arguments, op_id=None, *, timeout_ms=None):
        return await asyncio.to_thread(self._call_sync, server, tool, arguments, op_id, timeout_ms)

    def _call_sync(self, server, tool, arguments, op_id=None, timeout_ms=None):
        response = _rpc_sync("call", {"server": server, "tool": tool,
                                      "arguments": arguments, "op_id": op_id, "timeout_ms": timeout_ms})
        result = response["result"]
        # Keep the exact result as .raw. .structured is only an alias; content,
        # refs, etags, metadata, media and structuredContent remain untouched.
        if result.get("isError"):
            error = ToolError(result)
            error.server, error.tool = server, tool
            error.request_op_id = response["request_op_id"]
            raise error
        return MCPResult(result, response["request_op_id"])


def _signature(tool):
    """`name(required: type, optional: type = ...)` from a tool's input schema."""
    schema = tool.get("inputSchema") or {}
    required = schema.get("required") or []
    fields = []
    for name, spec in sorted((schema.get("properties") or {}).items(), key=lambda item: item[0] not in required):
        kind = spec.get("type") if isinstance(spec, dict) else None
        if isinstance(spec, dict) and "enum" in spec:
            kind = " | ".join(json.dumps(choice) for choice in spec["enum"])
        kinds = kind if isinstance(kind, list) else [kind]
        kind = " | ".join({"string": "str", "integer": "int", "number": "float", "boolean": "bool",
                           "array": "list", "object": "dict", "null": "None"}.get(item, item or "any")
                          for item in kinds)
        fields.append(f"{name}: {kind}" if name in required else f"{name}: {kind} = ...")
    return f"{tool['name']}({', '.join(fields)})"


class Server:
    """One MCP server's tools as functions.

        page = bboxy.knowledge_search(query="type:task status:open")
        task = bboxy.task_status({"task": page.items[0].ref.slug})

    Arguments are keywords or one positional dict, passed to the tool unchanged.
    `await` is optional: the call has finished when it returns. For calls that
    should overlap, use `asyncio.gather` over `mcp.call(...)`.
    The call returns the tool's data (`MCPResult.data`); a tool error raises
    ToolError with the server's own code, message and hints. `_timeout_ms=` bounds
    this one call and `_op_id=` names its receipt; neither reaches the tool.
    """
    def __init__(self, name):
        self._name = name

    def __repr__(self):
        return f"<mcp server {self._name}: await {self._name}.tools() lists its functions>"

    def tools(self):
        """Every tool of this server as `{name, signature, description}`. `await` is optional."""
        return Rows([Object({"name": tool["name"], "signature": _signature(tool),
                             "description": tool.get("description", "")})
                     for tool in mcp._all(self._name)])

    def describe(self, tool):
        """One tool's signature, description and exact input schema. `await` is optional."""
        for found in mcp._all(self._name):
            if found["name"] == tool:
                return Data({"server": self._name, "name": tool, "signature": _signature(found),
                             "description": found.get("description", ""),
                             "input_schema": found.get("inputSchema")})
        raise AttributeError(f"{self._name} has no tool {tool!r}; await {self._name}.tools() lists them")

    def __getattr__(self, tool):
        if tool.startswith("_"):
            raise AttributeError(tool)

        def function(arguments=None, /, *, _op_id=None, _timeout_ms=None, **fields):
            if arguments is not None and fields:
                raise TypeError("pass arguments as keywords or as one dict, not both")
            if arguments is not None and not isinstance(arguments, dict):
                raise TypeError(f"{self._name}.{tool} takes keywords or one dict of arguments")
            return _ready(mcp._call_sync(self._name, tool, fields if arguments is None else arguments,
                                         _op_id, _timeout_ms).data)
        function.__name__ = function.__qualname__ = tool
        return function


class MCPResult(Object):
    def __init__(self, result, operation):
        super().__init__(result)
        self.request_op_id = operation

    @property
    def text(self):
        """The result's text blocks joined."""
        return "".join(block.get("text", "") for block in self.get("content") or []
                       if isinstance(block, dict) and block.get("type") == "text")

    @property
    def data(self):
        """What the tool returned: structuredContent, else its text parsed as JSON, else the text."""
        structured = self.get("structuredContent")
        if structured is not None:
            return structured
        try:
            return _objects(json.loads(self.text))
        except ValueError:
            return self.text

    @property
    def raw(self):
        return dict(self)

    @property
    def structured(self):
        return self.get("structuredContent")

    @property
    def hints(self):
        data = self.get("structuredContent")
        return data.get("hints", []) if isinstance(data, dict) else []


class CommandResult(Object):
    """What `commands.run` returns; reads like `sh`: `.code`, `.ok`, `.out`, `.err`."""
    @property
    def code(self):
        return self["exit_code"]

    @property
    def ok(self):
        return self["exit_code"] == 0

    @property
    def out(self):
        return base64.b64decode(self["stdout_base64"]).decode(errors="replace")

    @property
    def err(self):
        return base64.b64decode(self["stderr_base64"]).decode(errors="replace")

    @property
    def stdout_bytes(self):
        return base64.b64decode(self["stdout_base64"])

    @property
    def stderr_bytes(self):
        return base64.b64decode(self["stderr_base64"])

    def json(self):
        data = self.stdout_bytes
        if self.get("stdout_truncated"):
            raise ValueError(
                f"command stdout truncated (retained {len(data)} of {self.stdout_total_bytes} bytes). "
                "stdout_resource contains only the prefix. Narrow the output or redirect it "
                "to a file in the original command. Do not replay mutating commands."
            )
        return json.loads(data)


class HostError(RuntimeError):
    """Something on another machine failed; the message starts with its name.
    `.host` is the machine, `.result` the command result when there is one."""
    def __init__(self, host, message, result=None):
        super().__init__(f"{host}: {message}")
        self.host, self.result = host, result


class Commands:
    def __init__(self, host=None):
        self._host = host

    async def run(self, argv, *, cwd=None, input=None, json_input=_UNSET, timeout_ms=None, check=False):
        if not isinstance(argv, (list, tuple)) or not argv:
            raise TypeError("commands.run requires a nonempty argv list")
        if json_input is not _UNSET:
            if input is not None:
                raise TypeError("input and json_input are mutually exclusive")
            input = json.dumps(json_input, ensure_ascii=False)
        if isinstance(input, bytes):
            encoded = base64.b64encode(input).decode()
        elif input is None:
            encoded = None
        elif isinstance(input, str):
            encoded = base64.b64encode(input.encode()).decode()
        else:
            raise TypeError("input requires str, bytes or None; use json_input for JSON values")
        result = CommandResult(await _rpc("command", {
            "argv": [os.fspath(x) for x in argv], "cwd": os.fspath(cwd) if cwd else None,
            "input_base64": encoded, "timeout_ms": timeout_ms,
            **({"host": self._host} if self._host else {}),
        }))
        if check and result["exit_code"] != 0:
            raise ToolError({"error": {"code": "command_failed", "host": self._host}, "command": result})
        return result

    async def shell(self, source, **kwargs):
        return await self.run(["/bin/sh", "-c", source], **kwargs)

    async def available(self, name):
        if self._host:
            found = await self.run(["/bin/sh", "-c", 'command -v -- "$1"', "sh", name])
            return _objects({"name": name, "path": found.out.strip() or None, "host": self._host})
        return await _rpc("available", {"name": name})

    def __getattr__(self, name):
        if name.startswith("_"):
            raise AttributeError(name)
        async def command(*args, **kwargs):
            return await self.run([name, *args], **kwargs)
        return command


class Shell(CommandResult, _Ready):
    """A completed shell command that can also be awaited."""
    def __str__(self):
        return self.out


def sh(command, *, check=False, input=None, cwd=None, timeout_ms=None):
    """Run a shell command and return its result at once.

        status = sh("git status --porcelain").out
        sh("cargo fmt --check", check=True)      # raises with stderr on a non-zero exit
    """
    return _sh(None, command, check, input, cwd, timeout_ms)


def _command(host, argv, *, input=None, cwd=None, timeout_ms=None, label=None):
    """One command, here or on `host`, done when this returns."""
    encoded = None if input is None else base64.b64encode(
        input if isinstance(input, bytes) else str(input).encode()).decode()
    arguments = {"argv": argv, "cwd": os.fspath(cwd) if cwd else None,
                 "input_base64": encoded, "timeout_ms": timeout_ms}
    if host:
        arguments["host"] = host
    if label:
        arguments["label"] = label
    return Shell(_rpc_sync("command", arguments))


def _sh(host, command, check, input, cwd, timeout_ms):
    if not isinstance(command, str):
        raise TypeError("sh takes one command string; for an argv list use commands.run([...])")
    result = _command(host, ["/bin/sh", "-c", command], input=input, cwd=cwd, timeout_ms=timeout_ms)
    if check and not result.ok:
        said = f"`{command}` exited {result.code}\n{result.err or result.out}".rstrip()
        if host:
            raise HostError(host, said, result)
        raise RuntimeError(said)
    return result


class Files:
    """Small file helpers for the edits scripts do most. `fs` is where the run
    is; `host("name").fs` and `local.fs` are the same helpers on that machine,
    where a relative path starts in the machine's directory and `~` is its home."""
    # One callback holds 8 MiB and a command's kept output 1 MiB: move a file in pieces.
    _PIECE = 512 * 1024
    # `~` reaches the machine as text; this is the script that reads it.
    _PATH = 'p=$1; case $p in "~") p=$HOME;; "~/"*) p=$HOME/${p#"~/"};; esac; '

    def __init__(self, machine=None):
        self._machine = machine

    def _there(self, verb, script, path, *arguments, input=None):
        host = self._machine.name
        done = _command(host, ["/bin/sh", "-c", self._PATH + script, "sh", os.fspath(path), *arguments],
                        input=input, label=f"{verb} {os.fspath(path)}")
        if not done.ok or done.get("stdout_truncated"):
            raise HostError(host, f"cannot {verb} {os.fspath(path)}: "
                            + (done.err.strip() or f"exit {done.code}"), done)
        return done

    def read_bytes(self, path):
        """A file's bytes, whole."""
        if self._machine is None:
            with open(path, "rb") as source:
                return source.read()
        size = int(self._there("read", 'test -f "$p" || { echo "no such file" >&2; exit 1; }; wc -c < "$p"',
                               path).out.split()[0])
        pieces = []
        for offset in range(0, size, self._PIECE):
            pieces.append(self._there("read", 'tail -c +"$2" -- "$p" | head -c "$3"', path,
                                      str(offset + 1), str(self._PIECE)).stdout_bytes)
        data = b"".join(pieces)
        if len(data) != size:
            raise HostError(self._machine.name, f"cannot read {os.fspath(path)}: it changed while being read "
                            f"({len(data)} of {size} bytes)")
        return data

    def write_bytes(self, path, data):
        """Write a file whole from bytes; returns the bytes written."""
        if not isinstance(data, (bytes, bytearray, memoryview)):
            raise TypeError("write_bytes takes bytes; use write for text")
        data = bytes(data)
        if self._machine is None:
            with open(path, "wb") as output:
                return output.write(data)
        self._there("write", 'cat > "$p"', path, input=data[:self._PIECE])
        for offset in range(self._PIECE, len(data), self._PIECE):
            self._there("write", 'cat >> "$p"', path, input=data[offset:offset + self._PIECE])
        return len(data)

    def _text(self, path, errors):
        if self._machine is None:
            return open(path, encoding="utf-8", errors=errors).read()
        return self.read_bytes(path).decode("utf-8", errors=errors)

    def _save(self, path, text):
        if self._machine is None:
            with open(path, "w", encoding="utf-8") as output:
                return output.write(text)
        self.write_bytes(path, text.encode("utf-8"))
        return len(text)

    def read(self, path):
        """A text file's contents."""
        return Text(self._text(path, "replace"))

    def write(self, path, text):
        """Write a text file whole; returns the characters written."""
        if not isinstance(text, str):
            raise TypeError("write takes text; use write_bytes for bytes")
        return self._save(path, text)

    def lines(self, path, start=1, end=None):
        """Numbered lines `start..end` of a text file, as one string."""
        rows = self._text(path, "replace").splitlines()
        end = len(rows) if end is None else min(end, len(rows))
        return Text("".join(f"{number}\t{rows[number - 1]}\n" for number in range(max(start, 1), end + 1)))

    def replace(self, path, old, new, *, count=1):
        """Replace `old` with `new` in a file, exactly `count` times (None: every one).

        Raises without writing when `old` occurs a different number of times, and
        says how many it found and where the closest line is.
        """
        text = self._text(path, "strict")
        found = text.count(old)
        if found == 0 or (count is not None and found != count):
            first = old.strip().splitlines()[0] if old.strip() else ""
            near = [f"{number}: {line.strip()}" for number, line in enumerate(text.splitlines(), 1)
                    if first and (first[:24] in line or line.strip()[:24] in first) and line.strip()][:3]
            raise ValueError(f"{path}: expected {count if count is not None else 'at least 1'} occurrence(s) "
                             f"of the old text, found {found}; nothing was written"
                             + ("; closest lines: " + " | ".join(near) if near and not found else ""))
        self._save(path, text.replace(old, new) if count is None else text.replace(old, new, count))
        done = found if count is None else count
        # The card shows the edit as a diff's line counts; the text stays here.
        where = f"{self._machine.name}:{os.fspath(path)}" if self._machine else os.fspath(path)
        _rpc_sync("edited", {"path": where, "line": text[:text.index(old)].count("\n") + 1,
                             "removed": done * len(old.splitlines()), "added": done * len(new.splitlines())})
        return done


class Machine:
    """Another machine as a value: the same `sh`, `commands` and `fs`, there.

        box = host("build-box")
        box.sh("make test", check=True)
        box.fs.write_bytes("out.tar", fs.read_bytes("out.tar"))   # copy a file over

    Every command result carries `.host`, every step line starts with the
    machine's name, and a failure raises `HostError` or `ToolError` naming it.
    """
    _RESULT = "\x1ebboxy450-result\x1e"

    def __init__(self, name):
        self.name = name
        # In a run that is already here, "local" needs no detour.
        self._host = None if name == "local" and not _remote else name
        self.commands = Commands(self._host)
        self.fs = Files(self if self._host else None)

    def __repr__(self):
        return f"host({self.name!r})"

    def sh(self, command, *, check=False, input=None, cwd=None, timeout_ms=None):
        """Run a shell command on this machine and return its result at once."""
        return _sh(self._host, command, check, input, cwd, timeout_ms)

    def python(self, block, *args, timeout_ms=None, **kwargs):
        """Run a block of Python on this machine.

        A source string runs as a script and returns the command result. A
        function runs there with these JSON arguments and its JSON return value
        comes back; what it prints is printed here. The function travels as its
        source, so it is a top-level `def` that imports what it needs inside.
        """
        if isinstance(block, str):
            if args or kwargs:
                raise TypeError("arguments go to a function; a source string takes none")
            return _command(self._host, ["python3", "-I", "-"], input=block, timeout_ms=timeout_ms,
                            label="python " + (block.strip().splitlines() or [""])[0][:80])
        if not inspect.isfunction(block) or block.__name__ == "<lambda>":
            raise TypeError("python takes a source string or a top-level def")
        try:
            source = __import__("textwrap").dedent(inspect.getsource(block))
        except (OSError, TypeError):
            raise TypeError(f"cannot read the source of {block.__name__}; pass a top-level def "
                            "from this run or a source string") from None
        try:
            sent = json.dumps([args, kwargs])
        except (TypeError, ValueError) as error:
            raise TypeError(f"arguments to {block.__name__} must be JSON: {error}") from None
        program = (f"{source}\nimport json as _json, sys as _sys\n_sent = _json.loads({sent!r})\n"
                   f"_value = {block.__name__}(*_sent[0], **_sent[1])\n_sys.stdout.flush()\n"
                   f"_sys.stdout.write({self._RESULT!r} + _json.dumps(_value))\n")
        done = _command(self._host, ["python3", "-I", "-"], input=program, timeout_ms=timeout_ms,
                        label=f"python {block.__name__}()")
        said, mark, value = done.out.rpartition(self._RESULT)
        if said or (not mark and done.out):
            print(said if mark else done.out, end="")
        if not done.ok or not mark or done.get("stdout_truncated"):
            raise HostError(self.name, f"{block.__name__}() did not return (exit {done.code})\n"
                            f"{done.err.strip()}".rstrip(), done)
        return _objects(json.loads(value))


class Hosts:
    """Machines as values. `host("name")` is a machine from Settings → Machines
    by name (it starts in that machine's directory) or any ssh destination;
    `local` is this machine, also from inside a run that was moved elsewhere.

        box = host("build-box")
        rows = host.map(["a", "b"], lambda box: box.sh("uptime").out)
    """
    def __call__(self, name):
        if not isinstance(name, str) or not name:
            raise TypeError("host takes a machine name or an ssh destination")
        return Machine(name)

    def list(self):
        """The machines in Settings: [{name, kind, directory, python, problem}]."""
        return Rows(_objects(row) for row in _rpc_sync("hosts", {}))

    def map(self, names, block, *, workers=8):
        """Run `block(machine)` for each name, eight at a time. One row per
        machine, in order: {host, ok, result, error}. A failure on one machine
        is its row, never an exception here."""
        names = [name.name if isinstance(name, Machine) else name for name in names]

        def one(name):
            try:
                return {"host": name, "ok": True, "result": block(self(name)), "error": None}
            except Exception as error:
                said = str(error) if isinstance(error, HostError) else f"{name}: {type(error).__name__}: {error}"
                return {"host": name, "ok": False, "result": None, "error": said}
        from concurrent.futures import ThreadPoolExecutor
        with ThreadPoolExecutor(max_workers=max(1, min(int(workers), 8))) as pool:
            return Rows(_objects(row) for row in pool.map(one, names))


class Store:
    """Values kept for the whole session, one JSON file per key, so a later call
    filters what an earlier call fetched without the data passing through the model.

        store["rows"] = bboxy.task_list()["items"]        # one call
        [row.title for row in store["rows"] if row.open]  # a later call

    A key is any string of 1 to 128 characters (a path such as "specs/a" is fine;
    it is stored percent-encoded). Values are JSON with byte limits per value
    and per session. The run's result lists what it wrote.
    """
    _KEY = re.compile(r"[A-Za-z0-9_.-]{1,64}")
    _LIMIT = 64 * 1024 * 1024
    _SESSION_LIMIT = 256 * 1024 * 1024

    def __init__(self, directory):
        self._directory = directory
        self._watching = os.path.join(directory, ".watching")

    def path(self, key):
        """The file that holds `key`, to hand to a command."""
        if not isinstance(key, str) or not 1 <= len(key) <= 128 or any(c.isprintable() is False and c != " " for c in key):
            raise ValueError(f"store key must be a string of 1 to 128 characters, got {key!r}")
        # A plain key keeps its old file name; anything else is percent-encoded.
        name = key if self._KEY.fullmatch(key) else urllib.parse.quote(key, safe="")
        return os.path.join(self._directory, name + ".json")

    def _subscription(self, key):
        # One hint per session. The host owns all subscription state.
        if not _remote and os.path.isdir(self._watching):
            return _rpc_sync("watch", dict(op="get", key=key))

    def __setitem__(self, key, value):
        path = self.path(key)
        sub = self._subscription(key)
        data = json.dumps(value, ensure_ascii=False).encode()
        if len(data) > self._LIMIT:
            raise ValueError(f"store[{key!r}] is {len(data)} bytes as JSON; one value holds at most "
                             f"{self._LIMIT} (64 MiB). Split it across keys or write a file")
        os.makedirs(self._directory, mode=0o700, exist_ok=True)
        directory = os.open(self._directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        try:
            # All workers of this session share the directory inode. Hold the
            # lock from accounting through publication so writers cannot both
            # spend the same remaining bytes.
            fcntl.flock(directory, fcntl.LOCK_EX)
            changed = False
            if sub:
                try:
                    previous = self[key]
                    changed = json.dumps(previous, sort_keys=True) != json.dumps(json.loads(data), sort_keys=True)
                except (KeyError, ValueError, UnicodeError):
                    changed = True
            name = os.path.basename(path)
            total = len(data)
            with os.scandir(directory) as entries:
                for entry in entries:
                    if entry.name == name or not entry.name.endswith(".json"):
                        continue
                    try:
                        if entry.is_file(follow_symlinks=False):
                            total += entry.stat(follow_symlinks=False).st_size
                    except FileNotFoundError:
                        # A concurrent delete or clear only frees space.
                        pass
            if total > self._SESSION_LIMIT:
                raise ValueError(f"store[{key!r}] would use {total} bytes of session store; "
                                 f"session budget is {self._SESSION_LIMIT} bytes. "
                                 "Delete keys or write a file")
            handle, temporary = tempfile.mkstemp(dir=self._directory, suffix=".tmp")
            try:
                with os.fdopen(handle, "wb") as output:
                    output.write(data)
                os.replace(temporary, path)
            except BaseException:
                os.unlink(temporary)
                raise
        finally:
            os.close(directory)
        _rpc_sync("stored", {"key": key, "bytes": len(data), "changed": changed,
                             "watch_id": sub and sub["id"]})

    def __getitem__(self, key):
        try:
            with open(self.path(key), encoding="utf-8") as source:
                return _objects(json.load(source))
        except FileNotFoundError:
            raise KeyError(key) from None

    def get(self, key, default=None):
        try:
            return self[key]
        except KeyError:
            return default

    def __contains__(self, key):
        return os.path.isfile(self.path(key))

    def __delitem__(self, key):
        sub = self._subscription(key)
        try:
            directory = os.open(self._directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
            try:
                fcntl.flock(directory, fcntl.LOCK_EX)
                os.remove(self.path(key))
            finally:
                os.close(directory)
        except FileNotFoundError:
            raise KeyError(key) from None
        _rpc_sync("stored", {"key": key, "bytes": None, "changed": bool(sub),
                             "watch_id": sub and sub["id"]})

    def keys(self):
        try:
            names = os.listdir(self._directory)
        except FileNotFoundError:
            return []
        return sorted(urllib.parse.unquote(name[:-5]) for name in names if name.endswith(".json"))

    def __iter__(self):
        return iter(self.keys())

    def __len__(self):
        return len(self.keys())

    def setdefault(self, key, default=None):
        if key not in self:
            self[key] = default
        return self[key]

    def items(self):
        return [(key, self[key]) for key in self.keys()]

    def values(self):
        return [self[key] for key in self.keys()]

    def update(self, other=(), **values):
        for key, value in dict(other, **values).items():
            self[key] = value

    def pop(self, key, *default):
        try:
            value = self[key]
        except KeyError:
            if default:
                return default[0]
            raise
        del self[key]
        return value

    def clear(self):
        for key in self.keys():
            try:
                del self[key]
            except KeyError:
                pass
        _rpc_sync("stored", {"key": None})

    def __repr__(self):
        return f"<store {self.keys()}>"


class Watched:
    """A subscription cursor. Values always come from the original store."""
    def __init__(self, info):
        self.key, self.id, self.revision = info["key"], info["id"], info["revision"]

    @property
    def value(self):
        return store[self.key]

    def stop(self):
        return watch.stop(self.key, self.id)

    async def wait(self, timeout=30):
        """Return the next revision, or None on timeout or stop."""
        if not 0 <= timeout <= 300:
            raise ValueError("timeout must be 0..300 seconds")
        revision = await _rpc("watch", dict(op="wait", key=self.key, id=self.id,
                                            after=self.revision, ms=int(timeout*1000)))
        if revision is not None:
            self.revision = max(self.revision, revision)
        return revision


class Watches:
    """One subscription per session key. Repeating a registration keeps its cursor."""
    def __call__(self, source, key, *, wake=True):
        if source is not store or _remote:
            raise ValueError("watch the local session store")
        store.path(key)
        os.makedirs(store._watching, mode=0o700, exist_ok=True)
        return Watched(_rpc_sync("watch", dict(op="start", key=key, wake=bool(wake))))

    def list(self):
        return _rpc_sync("watch", dict(op="list"))

    def __getitem__(self, key):
        info = _rpc_sync("watch", dict(op="get", key=key))
        if info is None:
            raise KeyError(key)
        return Watched(info)

    def stop(self, key, identity=None):
        return bool(_rpc_sync("watch", dict(op="stop", key=key, id=identity)))

    def sample(self, key, read, *, every=30, until=None, wake=True):
        """Run a resource reader in this execution. Stop from another run with watch.stop."""
        if not 0.1 <= every <= 300:
            raise ValueError("every must be 0.1..300 seconds")
        sub = self(store, key, wake=wake)
        while True:
            value = read()
            if not _rpc_sync("watch", dict(op="get", key=key, id=sub.id)):
                return
            store[key] = value
            if until is not None and until(value):
                return value
            if not _rpc_sync("watch", dict(op="delay", key=key, id=sub.id, ms=int(every*1000))):
                return


class Shared:
    """Definitions kept for every session on this machine, by explicit request.

    A plain `def` lives for one run. Put `@shared` in front of a top-level
    function with a docstring and it becomes a global name in every later run,
    in this session and in every other one:

        @shared
        def open_titles():
            "Titles of the open tasks."
            return [t.title for t in bboxy.task_list(status="open")["items"]]

    The function's source is what is kept, so it must stand alone: it may use the
    worker's names (sh, store, bboxy, other shared functions) and must import
    what else it needs inside its body. `shared["limits"] = {...}` keeps a JSON
    value the same way. `shared.list()` says what exists, with each signature and
    docstring, plus this session's watched store keys; `shared.source(name)` is
    the code; `del shared[name]` removes it. Defining a name again replaces it.
    """
    _KEY = re.compile(r"[A-Za-z_][A-Za-z0-9_]{0,63}")
    _LIMIT = 1024 * 1024

    def __init__(self, directory, author):
        self._directory = directory
        self._author = author
        self._reserved = frozenset()
        # name -> why a kept definition did not load; one bad definition never stops a run.
        self.broken = {}

    def _path(self, name):
        if not isinstance(name, str) or not self._KEY.fullmatch(name):
            raise ValueError(f"a shared name is a Python identifier of at most 64 characters, got {name!r}")
        if name in self._reserved:
            raise ValueError(f"{name!r} is a built-in python_execute name; share it under another name")
        return os.path.join(self._directory, name + ".json")

    def _write(self, name, record):
        path = self._path(name)
        data = json.dumps({**record, **self._author, "name": name, "at": int(time.time())},
                          ensure_ascii=False).encode()
        if len(data) > self._LIMIT:
            raise ValueError(f"shared {name!r} is {len(data)} bytes; one definition holds at most {self._LIMIT} (1 MiB)")
        os.makedirs(self._directory, mode=0o700, exist_ok=True)
        handle, temporary = tempfile.mkstemp(dir=self._directory, suffix=".tmp")
        try:
            with os.fdopen(handle, "wb") as output:
                output.write(data)
            os.replace(temporary, path)
        except BaseException:
            os.unlink(temporary)
            raise

    def _read(self, name):
        try:
            with open(self._path(name), encoding="utf-8") as source:
                return json.load(source)
        except FileNotFoundError:
            raise KeyError(name) from None

    def _names(self):
        try:
            names = os.listdir(self._directory)
        except FileNotFoundError:
            return []
        return sorted(name[:-5] for name in names if name.endswith(".json"))

    def __call__(self, function):
        """The marker: `@shared` in front of a top-level function."""
        if not inspect.isfunction(function) or function.__name__ != function.__qualname__:
            raise TypeError("@shared marks a top-level function (def or async def), not a lambda, method or nested function")
        if not inspect.getdoc(function):
            raise ValueError(f"shared function {function.__name__!r} needs a docstring: it is how other sessions find it")
        lines = inspect.cleandoc("\n" + inspect.getsource(function)).splitlines()
        source = "\n".join(line for line in lines if line.strip() != "@shared") + "\n"
        body = ast.parse(source).body
        if len(body) != 1 or not isinstance(body[0], (ast.FunctionDef, ast.AsyncFunctionDef)):
            raise TypeError("@shared goes on its own line directly above one function")
        self._write(function.__name__, {"kind": "function", "source": source, "doc": inspect.getdoc(function),
                                        "signature": function.__name__ + str(inspect.signature(function))})
        self.broken.pop(function.__name__, None)
        return function

    def __setitem__(self, name, value):
        self._write(name, {"kind": "variable", "value": value})

    def __getitem__(self, name):
        record = self._read(name)
        if record.get("kind") == "function":
            return globals()[name]
        return _objects(record.get("value"))

    def __contains__(self, name):
        return isinstance(name, str) and bool(self._KEY.fullmatch(name)) and os.path.isfile(self._path(name))

    def __delitem__(self, name):
        record = self._read(name)
        os.remove(self._path(name))
        self.broken.pop(name, None)
        if record.get("kind") == "function":
            globals().pop(name, None)

    def source(self, name):
        """The kept source of a shared function."""
        record = self._read(name)
        if record.get("kind") != "function":
            raise KeyError(f"{name!r} is a shared variable, not a function")
        return Text(record["source"])

    def list(self):
        """What is shared: [{name, kind, signature, doc, seat, session, at}] for
        functions, {name, kind, bytes, ...} for variables, then this session's
        watched store keys as kind "watched"."""
        rows = []
        for name in self._names():
            try:
                record = self._read(name)
            except (KeyError, ValueError):
                continue
            row = {key: record.get(key) for key in ("name", "kind", "signature", "doc", "seat", "session", "at")
                   if record.get(key) is not None}
            if record.get("kind") == "variable":
                row["bytes"] = os.path.getsize(self._path(name))
            if name in self.broken:
                row["broken"] = self.broken[name]
            rows.append(row)
        try:
            watched = [] if _remote else watch.list()
        except BaseException:
            watched = []
        for item in watched or []:
            rows.append({**item, "name": item.get("key"), "kind": "watched"})
        return Rows(_objects(rows))

    def _load(self, reserved):
        """Define every kept function as a global before the run's own source."""
        self._reserved = frozenset(reserved)
        for name in self._names():
            try:
                record = self._read(name)
                if record.get("kind") != "function":
                    continue
                source, file = record["source"], f"<shared {name}>"
                linecache.cache[file] = (len(source), None, source.splitlines(True), file)
                exec(compile(source, file, "exec"), globals())
            except BaseException as error:
                self.broken[name] = f"{type(error).__name__}: {error}"

    def __repr__(self):
        return f"<shared {self._names()}>"


class KnowledgeRecord:
    """A KB locator. Reads are fresh and use the current seat's provider."""
    def __init__(self, path, kind=None):
        self.path, self.kind = path, kind

    def _read(self, **args):
        row = bboxy.knowledge_fetch(locator=self.path, **args)
        if self.kind and row.frontmatter.type != self.kind:
            raise ValueError(f"{self.path} is not a {self.kind}")
        return row

    def read(self):
        """Return the record with a complete body, pinning pages to one etag."""
        row = page = self._read()
        parts = [row.body]
        while page.get("next") is not None:
            page = self._read(body_offset=page.next, etag=row.etag)
            parts.append(page.body)
        row.update(body="".join(parts), body_truncated=False, truncated=False, next=None)
        return row

    @property
    def body(self):
        return self.read().body

    def compile(self, *, choices=None):
        """Resolve KB inputs. Map inference questions to authorized KB locators."""
        row = self._read(compile=True, choices=choices or {})
        graph = row.graph
        graph["etag"] = row.etag
        actions = [dict(choice, model=node.id) for node in graph.nodes if node.kind == "machine"
                   for choice in node.next.choices if choice.outcome == "accepted"]
        graph["next"] = _objects(dict(actions=actions, status=row.frontmatter.get("status"),
                                      verify=row.frontmatter.get("verify"), title=row.frontmatter.get("title"),
                                      brief=row.body, truncated=row.get("body_truncated", False)))
        return _ready(graph)

    @property
    def next(self):
        """Accepted model calls and recorded status, title and verification command."""
        return self.compile().next


def kb(path):
    """kb("specs/Slots.den").next or kb("notes/design.md").body"""
    return KnowledgeRecord(path)


def tasks(path):
    """tasks("slug/bla.den").next. A tasks/ prefix is optional."""
    return KnowledgeRecord("tasks/" + path.removeprefix("tasks/"), "task")


class Den:
    """Compile KB records with den.compile(locator). For files, graph and next
    return JSON objects or raise ValueError on invalid inputs. The remaining checks return
    data without printing. A verdict (unsound, does not conform) is a value,
    while a missing checker or a crash raises RuntimeError with its stderr.

        report = den.check("specs/outbox.den")
        report.sound or [(d.line, d.code, d.repair) for d in report.diagnostics]
    """
    def _run(self, *arguments, json_result=False):
        """`(verdict, stdout lines)`: exit 0 is True, exit 1 is False."""
        program = shutil.which("bboxy450-den")
        if program:
            argv = [program]
        else:
            directory = os.getcwd()
            while True:
                manifest = os.path.join(directory, "Cargo.toml")
                if os.path.isfile(manifest) and (
                        os.path.isfile(os.path.join(directory, "crates", "bboxy450-den", "Cargo.toml"))
                        or "bboxy450-den" in open(manifest, encoding="utf-8", errors="replace").read()):
                    argv = ["cargo", "run", "-q", "--manifest-path", manifest, "-p", "bboxy450-den", "--"]
                    break
                parent = os.path.dirname(directory)
                if parent == directory:
                    raise RuntimeError("bboxy450-den is not available: put it on PATH, or run inside "
                                       "a Cargo workspace that has the bboxy450-den crate")
                directory = parent
        result = Shell(_rpc_sync("command", {
            "argv": argv + [os.fspath(argument) for argument in arguments],
            "cwd": None, "input_base64": None, "timeout_ms": None,
        }))
        if result.code not in (0, 1):
            raise RuntimeError(f"bboxy450-den {arguments[0]} exited {result.code}\n{result.err or result.out}".rstrip())
        if json_result:
            if not result.ok:
                raise ValueError(result.err.strip() or result.out.strip())
            return _ready(json.loads(result.out))
        return result.ok, [line for line in result.out.splitlines() if line]

    def compile(self, locator, *, choices=None):
        """Compile a KB record by locator or handle."""
        record = locator if isinstance(locator, KnowledgeRecord) else kb(locator)
        return record.compile(choices=choices)

    def next(self, spec, trace=None):
        """Checked file intent, state and all choices after an optional trace file."""
        return self._run("next", spec, *(() if trace is None else (trace,)), json_result=True)

    def graph(self, root, *, bind=None, choices=None):
        """Compile local files. Bind exact locators to paths and questions to locators."""
        args = []
        for flag, entries in (("--bind", bind), ("--choose", choices)):
            for key, value in (entries or {}).items():
                args.extend((flag, key, value))
        return self._run("graph", root, *args, json_result=True)

    def check(self, path):
        """`{sound, records, diagnostics}` for a `.den` file or a directory of them.
        A diagnostic is `{path, code, line, column, record, message, repair}`."""
        sound, lines = self._run("check", "--json", path)
        records, diagnostics = [], []
        for line in lines:
            try:
                row = json.loads(line)
                records.extend(row["report"]["records"])
                diagnostics.extend({"path": row["path"], **found} for found in row["report"]["diagnostics"])
            except (ValueError, KeyError, TypeError):
                raise RuntimeError(f"bboxy450-den check printed an unexpected line: {line[:200]}") from None
        return Data(_objects({"sound": sound, "records": records, "diagnostics": diagnostics}))

    def lean(self, path, out=None):
        """Write the Lean modules of each sound spec that declares a theorem into
        `out` (a new temporary directory when None): `{sound, out, files, lines}`,
        where `lines` are the diagnostics of specs that produced nothing."""
        out = os.fspath(out) if out is not None else tempfile.mkdtemp(prefix="den-lean-")
        sound, lines = self._run("lean", "--out", out, path)
        made = [line for line in lines if line.partition(" -> ")[2].startswith(os.path.join(out, ""))]
        modules = [line.partition(" -> ")[2] for line in made]
        files = [module + suffix for module in modules for suffix in (".lean", "Check.lean", "Proof.lean")
                 if os.path.isfile(module + suffix)]
        return Data(_objects({"sound": sound, "out": out, "files": files,
                              "lines": [line for line in lines if line not in made]}))

    def replay(self, spec, *traces):
        """Does the spec allow each recorded trace: `{conforms, lines}`."""
        if not traces:
            raise TypeError("den.replay takes the spec and at least one trace file")
        conforms, lines = self._run("replay", spec, *traces)
        return Data(_objects({"conforms": conforms, "lines": lines}))

    def render(self, path, out):
        """Lower each sound spec to Markdown under `out`: `{sound, files, lines}`,
        where `lines` are the diagnostics of specs that were not written."""
        out = os.fspath(out)
        sound, lines = self._run("render", "--markdown", "--out", out, path)
        files, rest = [], []
        for line in lines:
            target = line.partition(" <- ")[0] if " <- " in line else line.removesuffix(" unchanged")
            if target != line and target.startswith(os.path.join(out, "")):
                files.append(target)
            else:
                rest.append(line)
        return Data(_objects({"sound": sound, "files": files, "lines": rest}))


# Inspired by "The bitter lesson for agent memory" (Hatchery,
# https://hatchery.build/blog/the-bitter-lesson-for-agent-memory): let the agent
# query its own event log with SQL instead of a memory store built ahead of it.
_SQL_VERSION = 1
# Derived and disposable: a pointer per event into the append-only session logs,
# so the log stays the one home of every event. Delete the file to rebuild it.
_SQL_SCHEMA = """
create table files(id integer primary key autoincrement, session text unique, path text, offset integer);
create table log(id integer primary key autoincrement, file integer, at integer, len integer,
  session text, seq integer, ts_ms integer, type text, turn text, item text, kind text, status text, name text);
create index log_session on log(session, seq);
create index log_type on log(type, kind, ts_ms);
create index log_item on log(item);
create index log_turn on log(turn);
create view events as select id, session, seq, ts_ms, type, turn, item, kind, status, name,
  json_extract(_line(file, at, len), '$.event') as event from log;
create virtual table events_fts using fts5(event, content='events', content_rowid='id');
create view sessions as
  with e as materialized (select session, ts_ms, event from events where type = 'session_started')
  select session, ts_ms as started_ms, json_extract(event, '$.meta.cwd') as cwd,
    json_extract(event, '$.meta.profile') as profile, json_extract(event, '$.meta.harness') as harness,
    json_extract(event, '$.meta.fork[0]') as forked_from, json_extract(event, '$.meta.vcs.repo') as repo,
    json_extract(event, '$.meta.vcs.branch') as branch, json_extract(event, '$.meta.vcs.commit') as "commit"
  from e;
create view turns as
  with e as materialized (select session, turn, ts_ms, event from events where type = 'turn_ended')
  select e.session, e.turn, s.ts_ms as started_ms, e.ts_ms as ended_ms,
    json_extract(e.event, '$.reason.reason') as reason,
    json_extract(e.event, '$.usage.input_tokens') as input_tokens,
    json_extract(e.event, '$.usage.output_tokens') as output_tokens,
    json_extract(e.event, '$.usage.cached_input_tokens') as cached_input_tokens,
    json_extract(e.event, '$.usage.reasoning_tokens') as reasoning_tokens,
    json_extract(e.event, '$.usage.cost_micros_usd') as cost_micros_usd
  from e left join log s on s.turn = e.turn and s.type = 'turn_started' and s.session = e.session;
create view items as
  select c.id, c.session, s.turn, c.item, c.kind, c.name, c.status, s.ts_ms as started_ms, c.ts_ms as ended_ms,
    json_extract(c.event, '$.body') as body
  from events c left join log s on s.item = c.item and s.type = 'item_started' and s.session = c.session
  where c.type = 'item_completed';
"""
# What each python_execute run did, from the execution records beside the session
# logs: one row per run and one per nested MCP call or shell command. Small and
# copied, because a record is rewritten while its run lives; still derived.
_SQL_CALLS = """
create table if not exists run_dirs(session text primary key, stamp integer);
create table if not exists runs(execution text primary key, session text, stamp integer, started_ms integer,
  duration_ms integer, status text, exit_code integer, cwd text, seat text, swarm text, tasks text, calls integer);
create index if not exists runs_session on runs(session, started_ms);
create table if not exists calls(execution text, seq integer, session text, id text, started_ms integer,
  duration_ms integer, kind text, server text, tool text, label text, arguments text, status text,
  exit_code integer, primary key(execution, seq));
create index if not exists calls_session on calls(session, started_ms);
create index if not exists calls_tool on calls(tool, status);
"""
_ULID = {letter: value for value, letter in enumerate("0123456789ABCDEFGHJKMNPQRSTVWXYZ")}


def _ulid_ms(text):
    """When a ULID was minted: runs and calls are named by one, so each has a start."""
    try:
        ms = 0
        for letter in str(text)[:10]:
            ms = ms * 32 + _ULID[letter]
        return ms
    except KeyError:
        return None


# Read-only views over the mux's own databases, when this seat runs under one.
# Each names the attached databases it needs; a view whose source is absent or
# has changed shape is left out and listed by `sql.tables()` with the reason.
_SQL_MUX = {
    "bus": (("seat_events", "swarm_events", "kb_events", "account_events"), None),
    "messages": (("swarm_state",), """
      select seq, id, sender, json_extract(r, '$.destination') as destination,
        json_extract(r, '$.thread_id') as thread, json_extract(r, '$.reply_to') as reply_to,
        json_extract(r, '$.kind') as kind, json_extract(r, '$.priority') as priority,
        json_extract(e, '$.role.name') as role, json_extract(r, '$.text') as text
      from (select seq, id, sender, cast(request as text) as r, cast(envelope as text) as e
            from swarm_state.msg_messages)"""),
    "docs": (("kb_state",), """
      select json_extract(v, '$.path') as path, json_extract(v, '$.id') as id,
        json_extract(v, '$.metadata.type') as type, json_extract(v, '$.metadata.status') as status,
        json_extract(v, '$.metadata.title') as title, json_extract(v, '$.metadata.assignee') as assignee,
        json_extract(v, '$.metadata.created') as created, json_extract(v, '$.metadata.updated') as updated,
        json_extract(v, '$.metadata') as metadata, json_extract(v, '$.body') as body
      from (select cast(value as text) as v from kb_state.kv where key like 'doc/%')"""),
    "tasks": (("kb_state",), """
      select path, id, title, status, assignee, updated,
             json_extract(metadata, '$.swarm') as swarm, json_extract(metadata, '$.verify') as verify, body
      from docs where type = 'task'"""),
    "deliveries": (("swarm_state",), """
      select m.id as message, d.recipient, d.agent, d.evidence, d.held, d.attempt
      from swarm_state.msg_deliveries d join swarm_state.msg_messages m on m.seq = d.message"""),
    "mcp_calls": ((), """
      select execution, seq, session, seat, swarm, server, tool, c.status, c.started_ms, c.duration_ms
      from calls c join runs using(execution, session) where server is not null"""),
}
_SQL_ABOUT = {
    "tasks": "KB tasks with owner and verify command. Filter by swarm and assignee, select body for the brief",
    "deliveries": "per-recipient evidence. Join messages on message = messages.id. Queued does not imply read",
    "mcp_calls": "recorded Python MCP calls across sessions. Check tools.search for current availability",
    "events": "every event of every harness session log on this machine (yours is `where session = ?`, sql.session); `event` is its JSON, read from the log on demand",
    "events_fts": "full text of messages, reasoning and tool calls: select e.session, e.seq, snippet(events_fts, 0, '[', ']', '…', 12) "
                  "from events_fts join events e on e.id = events_fts.rowid where events_fts match '\"make land\"'",
    "sessions": "one row per session: cwd, profile, fork parent, repository state at start",
    "turns": "one row per finished turn, with its token usage and cost",
    "items": "one row per finished item (kind: user_message, agent_message, reasoning, tool_call, native, usage, …); `body` is its JSON",
    "runs": "one row per python_execute run of every session: status, exit code, wall time, cwd, and the seat, swarm and "
            "task ids (JSON) it ran under; its source is the tool_call item whose "
            "json_extract(json_extract(body, '$.raw_output'), '$.execution_id') is `execution`",
    "calls": "every MCP call and shell command made inside a run, in order (`seq`): `label` is server.tool or the command "
             "line, `arguments` the redacted JSON that was asked (null for runs recorded before arguments were kept), with "
             "status, exit_code and duration_ms: select label, exit_code, duration_ms from calls "
             "where session = ? and kind = 'command' and status != 'succeeded' order by started_ms",
    "run_dirs": "the index behind `runs` and `calls`: which execution folders were read, and when they last changed",
    "log": "the index behind `events`: where each event's line sits in its session file",
    "files": "the session log files indexed so far",
    "bus": "signed mux events of this seat, its swarm, its knowledge root and the account; `payload` is JSON",
    "messages": "messages stored in this swarm",
    "docs": "knowledge-base records of this root (type: task, report, decision, spec, artifact, …); `metadata` is the frontmatter as JSON",
}


class Sql:
    """SQL over what this machine already records, read-only. SQLite with FTS5 and
    the JSON functions; nothing is copied: session events are read from their logs.

        sql.acp_options()                              # profile request and confirmed ACP settings
        sql.tables("task")                             # matching names, columns and availability
        sql("select name, count(*) n from items where kind = 'tool_call' group by 1 order by n desc limit 10")
        sql("select path, title from docs where type = ? and status = ?", "task", "open")
        sql.attach("mine", "some.sqlite")              # any other SQLite file, read-only
        sql.find("make-land", mine=True)               # full-text search, newest first; no quoting rules
        sql("select label, status, exit_code, duration_ms from calls where session = ? order by started_ms desc limit 20", sql.session)
                                                       # what python_execute runs did: every nested call and shell command
        sql.session                                    # this session's id, when it has a log
    """
    def __init__(self, sessions, context, session=None):
        self._sessions, self._context = sessions, context
        self.session = session if session and os.path.isfile(os.path.join(sessions, session + ".jsonl")) else None
        self._db, self._paths, self._handles, self._last = None, {}, {}, (None, None)
        self.unavailable = {}

    @property
    def path(self):
        """The derived index of the session logs."""
        return os.path.join(os.path.dirname(self._sessions), "sql", f"sessions-v{_SQL_VERSION}.sqlite")

    def acp_options(self, session=None):
        """Latest profile intent, effective settings and offered choices for this session."""
        rows = self("select json_extract(event, '$.config.acp_controls') as snapshot "
                    "from events where session=? and type='context_changed' "
                    "and json_type(event, '$.config.acp_controls')='object' order by seq desc limit 1",
                    session or self.session)
        if not rows:
            return None
        state = json.loads(rows[0].snapshot)
        state["effective"] = {o["category"]: o["current"] for o in state["options"]}
        return state

    def _line(self, file, at, length):
        key = (file, at)
        if self._last[0] == key:
            return self._last[1]
        try:
            handle = self._handles.get(file)
            if handle is None:
                if len(self._handles) >= 64:
                    for stale in self._handles.values():
                        stale.close()
                    self._handles.clear()
                handle = self._handles[file] = open(self._paths[file], "rb")
            handle.seek(at)
            text = handle.read(length).decode("utf-8", "replace")
        except (KeyError, OSError):
            text = None
        self._last = (key, text)
        return text

    def _connect(self):
        if self._db is not None:
            return self._db
        os.makedirs(os.path.dirname(self.path), mode=0o700, exist_ok=True)
        db = sqlite3.connect(self.path, timeout=0, isolation_level=None, uri=True)
        # WAL activation can return SQLITE_BUSY immediately even when SQLite
        # normally waits on writers. Another cold reader may be opening it.
        deadline = time.monotonic() + 5
        while True:
            try:
                db.execute("pragma journal_mode = wal")
                break
            except sqlite3.OperationalError as error:
                if (error.sqlite_errorcode != sqlite3.SQLITE_BUSY
                        or time.monotonic() >= deadline):
                    db.close()
                    raise
                time.sleep(0.01)
        db.execute("pragma busy_timeout = 600000")
        db.create_function("_line", 3, self._line, deterministic=True)
        db.execute("pragma synchronous = off")
        indexed = "select 1 from sqlite_master where name = 'log'"
        if not db.execute(indexed).fetchone():
            try:
                db.executescript("begin immediate;" + _SQL_SCHEMA + "commit;")
            except sqlite3.OperationalError:  # another seat made it first
                if db.in_transaction:
                    db.execute("rollback")
                if not db.execute(indexed).fetchone():
                    raise
        if not db.execute("select 1 from sqlite_master where name = 'calls'").fetchone():
            try:
                db.executescript("begin immediate;" + _SQL_CALLS + "commit;")
            except sqlite3.OperationalError:  # another seat is making it
                if db.in_transaction:
                    db.execute("rollback")
        self._ingest(db)
        self._ingest_runs(db)
        self._paths = dict(db.execute("select id, path from files"))
        self._db = db
        run, context = os.environ.get("BBOXY_RUN_DIR"), self._context
        if run:
            seat, swarm = context.get("seat_id"), context.get("swarm_id")
            root = (context.get("knowledge_binding") or {}).get("root_id")
            for name, owner, file in (("seat_events", seat and f"seat-{seat}", "events.sqlite"),
                                      ("swarm_events", swarm and f"swarm-{swarm}", "events.sqlite"),
                                      ("swarm_state", swarm and f"swarm-{swarm}", "object.sqlite"),
                                      ("kb_events", root and f"index-{root}", "events.sqlite"),
                                      ("kb_state", root and f"index-{root}", "object.sqlite"),
                                      ("account_events", "account", "events.sqlite")):
                if owner and os.path.isfile(os.path.join(run, owner, file)):
                    try:
                        self.attach(name, os.path.join(run, owner, file))
                    except Exception as error:
                        self.unavailable[name] = str(error)
        attached = {row[1] for row in db.execute("pragma database_list")}
        for view, (needs, body) in _SQL_MUX.items():
            have = [name for name in needs if name in attached]
            if body is None:
                body = " union all ".join(
                    f"select '{name.removesuffix('_events')}' as stream, seq, id, ts as ts_ms, subject, source, "
                    f"json_extract(cast(payload as text), '$.payload') as payload from {name}.events" for name in have)
            elif len(have) != len(needs):
                have = []
            if needs and not have:
                self.unavailable[view] = "its source database is not present for this seat"
                continue
            try:
                db.execute(f"create temp view {view} as {body}")
                db.execute(f"select * from {view} limit 0")
            except sqlite3.Error as error:
                db.execute(f"drop view if exists temp.{view}")
                self.unavailable[view] = str(error)
        db.execute("pragma query_only = on")
        return db

    def _ingest(self, db):
        """Index what the session logs gained since the last look. One transaction
        per file, so seats that start together share the work instead of repeating it."""
        known = {session: (file, offset) for file, session, offset in db.execute("select id, session, offset from files")}
        try:
            entries = [entry for entry in os.scandir(self._sessions) if entry.name.endswith(".jsonl") and entry.is_file()]
        except OSError:
            entries = []
        for entry in entries:
            session = entry.name[:-6]
            seen = known.pop(session, None)
            size = entry.stat().st_size
            if seen and seen[1] == size:
                continue
            db.execute("begin immediate")
            try:
                row = db.execute("select id, offset from files where session = ?", (session,)).fetchone()
                if row and row[1] > size:  # rewritten: not an append, so start it again
                    db.execute("delete from log where file = ?", (row[0],))
                    db.execute("delete from files where id = ?", (row[0],))
                    row = None
                if row is None:
                    row = (db.execute("insert into files(session, path, offset) values(?, ?, 0)",
                                      (session, entry.path)).lastrowid, 0)
                file, at = row
                with open(entry.path, "rb") as lines:
                    lines.seek(at)
                    for raw in lines:
                        if not raw.endswith(b"\n"):
                            break  # a line still being written
                        start, at = at, at + len(raw)
                        try:
                            record = json.loads(raw)
                            event = record["event"]
                            body = event.get("body")
                            body = body if isinstance(body, dict) else {}
                            status = event.get("status")
                            kind = event.get("kind") or body.get("kind")
                            added = db.execute(
                                "insert into log(file, at, len, session, seq, ts_ms, type, turn, item, kind, status, name) "
                                "values(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                                (file, start, len(raw), record.get("session"), record.get("seq"), record.get("ts_ms"),
                                 event.get("type"), event.get("turn"), event.get("item"), kind,
                                 status.get("status") if isinstance(status, dict) else None, body.get("name"))).lastrowid
                            if event.get("type") == "item_completed" and kind not in ("native", "usage"):
                                db.execute("insert into events_fts(rowid, event) values(?, json_extract(?, '$.event'))",
                                           (added, raw.decode("utf-8", "replace")))
                        except (ValueError, KeyError, TypeError, AttributeError):
                            continue  # not an event line; the log keeps it
                db.execute("update files set offset = ? where id = ?", (at, file))
                db.execute("commit")
            except BaseException:
                db.execute("rollback")
                raise
        for file, _ in known.values():  # the log is gone; so are its pointers
            db.execute("delete from log where file = ?", (file,))
            db.execute("delete from files where id = ?", (file,))

    def _ingest_runs(self, db):
        """Index the execution records that changed since the last look. A folder
        whose modification time is unchanged holds nothing new; one transaction per
        folder that does."""
        known = dict(db.execute("select session, stamp from run_dirs"))
        try:
            folders = [entry for entry in os.scandir(self._sessions) if entry.is_dir()]
        except OSError:
            folders = []
        for entry in folders:
            session, folder = entry.name, os.path.join(entry.path, "python")
            try:
                stamp = os.stat(folder).st_mtime_ns  # read before the files: a later save moves it again
                files = {item.name[:-5]: item for item in os.scandir(folder)
                         if item.name.endswith(".json") and not item.name.startswith(".") and item.is_file()}
            except OSError:
                continue
            if known.pop(session, None) == stamp:
                continue
            db.execute("begin immediate")
            try:
                have = dict(db.execute("select execution, stamp from runs where session = ?", (session,)))
                for execution, item in files.items():
                    try:
                        changed = item.stat().st_mtime_ns
                        if have.pop(execution, None) == changed:
                            continue
                        with open(item.path, "rb") as file:
                            record = json.load(file)
                        context = record.get("context") or {}
                        children = record.get("children") or []
                        db.execute("delete from calls where execution = ?", (execution,))
                        db.execute("insert or replace into runs values(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                                   (execution, session, changed, _ulid_ms(execution), record.get("duration_ms"),
                                    record.get("status"), record.get("exit_code"), record.get("cwd"),
                                    context.get("seat_id"), context.get("swarm_id"),
                                    json.dumps(context.get("task_ids") or []), len(children)))
                        for child in children:
                            result = child.get("result")
                            exit_code = child.get("exit_code")
                            if exit_code is None and isinstance(result, dict):
                                exit_code = result.get("exit_code")
                            asked = child.get("arguments")
                            db.execute("insert into calls values(?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                                       (execution, child.get("sequence"), session, child.get("id"),
                                        _ulid_ms(child.get("id")), child.get("duration_ms"), child.get("kind"),
                                        child.get("server"), child.get("tool"), child.get("label"),
                                        None if asked is None else json.dumps(asked, ensure_ascii=False),
                                        child.get("status"), exit_code if isinstance(exit_code, int) else None))
                    except (OSError, ValueError, AttributeError, TypeError, sqlite3.IntegrityError):
                        continue  # not a record, or one replaced mid-read: the next look takes it
                for execution in have:  # the record was cleaned; so are its rows
                    db.execute("delete from calls where execution = ?", (execution,))
                    db.execute("delete from runs where execution = ?", (execution,))
                db.execute("insert or replace into run_dirs values(?, ?)", (session, stamp))
                db.execute("commit")
            except BaseException:
                db.execute("rollback")
                raise
        for session in known:
            db.execute("delete from calls where session = ?", (session,))
            db.execute("delete from runs where session = ?", (session,))
            db.execute("delete from run_dirs where session = ?", (session,))

    def attach(self, name, path):
        """Attach any SQLite file read-only as schema `name`: `sql("select * from name.table")`."""
        if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name):
            raise ValueError("a schema name is letters, digits and underscores")
        db = self._db if self._db is not None else self._connect()
        db.execute("attach database ? as ?",
                   ("file:" + urllib.parse.quote(os.path.abspath(os.fspath(path))) + "?mode=ro", name))

    def find(self, text, mine=False, session=None, kind=None, limit=20):
        """Full-text search of messages, reasoning and tool calls, newest first:
        `[{session, seq, at, kind, name, hit}]`. `text` is matched as a phrase, so
        punctuation is safe; `mine=True` keeps to this session, `kind` to one item
        kind. Read around a hit with
        `sql("select seq, kind, name, event from events where session = ? and seq between ? and ?", s, a, b)`."""
        if mine and not self.session:
            raise LookupError("this run has no session log of its own; pass session=")
        where, params = "", ['"' + str(text).replace('"', '""') + '"']
        for column, value in (("session", self.session if mine else session), ("kind", kind)):
            if value:
                where += f" and l.{column} = ?"
                params.append(value)
        return self("select l.session, l.seq, datetime(l.ts_ms / 1000, 'unixepoch', 'localtime') as at, l.kind, l.name, "
                    "snippet(events_fts, 0, '[', ']', '…', 16) as hit from events_fts join log l on l.id = events_fts.rowid "
                    f"where events_fts match ?{where} order by events_fts.rowid desc limit ?", [*params, int(limit)])

    def tables(self, match=""):
        """Filter by case-insensitive name substring. Return name, kind, columns, about, then
        `{name, unavailable}` for each view this seat has no source for."""
        db, out = self._connect(), []
        for schema in [row[1] for row in db.execute("pragma database_list")]:
            for name, kind in db.execute(
                    f"select name, type from [{schema}].sqlite_master where type in ('table', 'view') "
                    "and lower(substr(name, 1, 7)) != 'sqlite_' order by name").fetchall():
                if schema == "main" and name.startswith("events_fts_"):
                    continue
                columns = [row[0] for row in db.execute("select name from pragma_table_info(?, ?)",
                                                         (name, schema))]
                out.append({"name": name if schema in ("main", "temp") else f"{schema}.{name}", "kind": kind,
                            "columns": columns, "about": _SQL_ABOUT.get(name, "") if schema in ("main", "temp") else ""})
        out.extend({"name": name, "unavailable": reason} for name, reason in self.unavailable.items())
        if match:
            match = match.casefold()
            out = [row for row in out if match in row["name"].casefold()]
        return Rows(_objects(out))

    def __call__(self, query, *params):
        """Rows as objects: `sql("select … where kind = ?", "tool_call")[0].name`.
        One dict argument binds `:name` parameters."""
        if len(params) == 1 and isinstance(params[0], (dict, list, tuple)):
            params = params[0]
        db = self._connect()
        db.set_authorizer(_sql_authorize_query)
        try:
            cursor = db.execute(query, params)
            columns = [column[0] for column in cursor.description or ()]
            return Rows(Object(zip(columns, (_sql_value(value) for value in row))) for row in cursor)
        except sqlite3.OperationalError as error:
            hint = _sql_hint(str(error), query)
            if not hint:
                raise
            raise sqlite3.OperationalError(f"{error}. {hint}") from None
        finally:
            db.set_authorizer(None)


# The query API cannot change connection settings or open files through SQL.
# Sql.attach() validates the schema and supplies SQLite's read-only URI mode.
_SQL_INSPECTION_PRAGMAS = frozenset((
    "foreign_key_list", "index_info", "index_list", "index_xinfo",
    "table_info", "table_xinfo",
))
_SQL_READ_PRAGMAS = _SQL_INSPECTION_PRAGMAS | frozenset((
    "application_id", "collation_list", "compile_options", "database_list",
    "data_version", "encoding", "freelist_count", "function_list", "module_list",
    "page_count", "pragma_list", "query_only", "schema_version", "table_list", "user_version",
))


def _sql_authorize_query(action, name, value, _database, _source):
    if action in (sqlite3.SQLITE_ATTACH, sqlite3.SQLITE_DETACH):
        return sqlite3.SQLITE_DENY
    if action == sqlite3.SQLITE_PRAGMA:
        allowed = _SQL_INSPECTION_PRAGMAS if value is not None else _SQL_READ_PRAGMAS
        if name.lower() not in allowed:
            return sqlite3.SQLITE_DENY
    return sqlite3.SQLITE_OK


def _sql_hint(error, query):
    """What to write instead, for the two mistakes a first query makes."""
    if "rowid" in error:
        return "A view has no rowid: join with `events.id = events_fts.rowid`, or use sql.find(text)"
    if " match " in query.lower() and (error.startswith("fts5:") or error.startswith("no such column")):
        return "In a match, text with punctuation is a quoted phrase: match '\"make-land\"'; sql.find(text) quotes it for you"
    return None


def _sql_value(value):
    if isinstance(value, bytes):
        try:
            return value.decode("utf-8")
        except UnicodeDecodeError:
            return value.hex()
    return value


# The host keeps at most 64 KiB of emitted values for one run.
_EMIT_ROOM = [56 * 1024]


def emit(value):
    """Return a JSON value from the run. A value that no longer fits inline is
    written to a file and replaced by `{spilled, bytes, head}`: the run never
    fails because its answer was large."""
    data = json.dumps(value, ensure_ascii=False, default=str)
    if len(data.encode()) > _EMIT_ROOM[0]:
        directory = os.path.join(tempfile.gettempdir(), "bboxy-python", _execution)
        os.makedirs(directory, exist_ok=True)
        path = os.path.join(directory, f"emit-{len(os.listdir(directory))}.json")
        with open(path, "w", encoding="utf-8") as output:
            output.write(data)
        value = {"spilled": path, "bytes": len(data.encode()), "head": data[:1000]}
    else:
        value = json.loads(data)
    _EMIT_ROOM[0] -= len(json.dumps(value, ensure_ascii=False).encode()) + 16
    _rpc_sync("emit", {"value": value})


class _Displayed(Data):
    """The result of an image already sent to the transcript."""


def _artifact_pin(value):
    if not isinstance(value, dict):
        return None
    identity, revision = value.get("id"), value.get("revision")
    if (isinstance(identity, str) and re.fullmatch(r"[0-7][0-9A-HJKMNP-TV-Z]{25}", identity)
            and type(revision) is int and 0 < revision < 2**64):
        return {"id": identity, "revision": revision}
    return None


def _display_reference(saved, *, pinned=False):
    if _artifact_pin(saved) is None or saved.get("media_type") not in ("image/svg+xml", "image/png"):
        raise ValueError("display requires a stored SVG or PNG image")
    live = f"![[artifact:{saved['id']}]]"
    snapshot = f"![[artifact:{saved['id']}:{saved['revision']}]]"
    _rpc_sync("display", {"reference": snapshot if pinned or saved.get("reference") == snapshot else live})
    return _Displayed(saved)


def _stage_artifact(payload, store):
    if len(payload) > 16 * 1024 * 1024:
        raise ValueError("export exceeds the staged artifact limit")
    with tempfile.TemporaryDirectory(prefix=".bboxy-display-", dir=execution["chart_export"]["staging"]) as directory:
        path = os.path.join(directory, "payload")
        with open(path, "xb") as file:
            file.write(payload)
        return store(path)


def _write_artifact(tool, **arguments):
    # The root projector can briefly own publication between writes. Each
    # retry has a fresh child receipt, only after an explicit non-admission.
    delays = iter((0.02, 0.04, 0.08, 0.16, 0.32, 0.64))
    while True:
        try:
            return tool(**arguments)
        except ToolError as error:
            delay = next(delays, None)
            if (delay is None or error.code != "provider_busy" or error.unknown
                    or error.result.get("structuredContent", {}).get("status") != "rejected"):
                raise
            time.sleep(delay)


def _capture_json(media_type, data):
    payload = json.dumps(data, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode()
    if len(payload) <= 262144:
        return _write_artifact(bboxy.artifact_store, media_type=media_type, content=data)
    return _stage_artifact(payload, lambda path: _write_artifact(
        bboxy.artifact_store, media_type=media_type, source_path=path))


def display(plot, inputs=(), update=None):
    """Send a retained image to the transcript. Update a saved SVG with its expected revision."""
    pin = _artifact_pin(plot)
    if pin is not None:
        if inputs or update is not None:
            raise ValueError("displaying a saved image does not take inputs or an update")
        if "reference" not in plot:
            return _display_reference(bboxy.artifact_read(**pin), pinned=True)
        return _display_reference(plot)
    expected = None if update is None else _artifact_pin(update)
    if update is not None and (expected is None or update.get("media_type") != "image/svg+xml"):
        raise ValueError("update requires the saved metadata of an SVG")
    reason = _launch.get("chart_export_unavailable")
    if reason:
        raise RuntimeError(f"chart export is unavailable: {reason}")
    exporter = execution["chart_export"]
    import importlib.util
    module = importlib.util.spec_from_file_location("_bboxy_chart_export", exporter["module"])
    if module is None or module.loader is None:
        raise RuntimeError("chart exporter module is unavailable")
    helper = sys.modules.get(module.name)
    if helper is None:
        helper = importlib.util.module_from_spec(module)
        # Load trusted bundle source without writing bytecode into signed app resources.
        source = module.loader.get_source(module.name)
        if source is None:
            raise RuntimeError("chart exporter source is unavailable")
        exec(compile(source, exporter["module"], "exec"), helper.__dict__)
        sys.modules[module.name] = helper
    svg, definition, snapshots = helper.prepare_plot(plot, exporter["fonts"])
    inputs = list(inputs)
    if len(inputs) + len(snapshots) >= 32:
        raise ValueError("chart capture exceeds its 32 total input pins")
    declared = []
    for data in [*snapshots, *inputs]:
        pin = _artifact_pin(data)
        if pin is None:
            if hasattr(data, "to_dict"):
                data = data.to_dict(orient="records")
            pin = _artifact_pin(_capture_json("application/json", data))
        declared.append(pin)
    definition_type = ("application/json" if definition["export"].get("backend") == "matplotlib"
                       else "application/vnd.vegalite.v5+json")
    definition = _capture_json(definition_type, definition)
    declared.append(_artifact_pin(definition))
    if expected is None:
        write = lambda path: _write_artifact(
            bboxy.artifact_store, media_type="image/svg+xml", source_path=path, inputs=declared)
    else:
        write = lambda path: _write_artifact(
            bboxy.artifact_update, id=expected["id"], expected_revision=expected["revision"],
            source_path=path, inputs=declared)
    return _display_reference(_stage_artifact(svg, write))


class Attention:
    """Own-seat message overrides. Destinations are message paths, not file watches."""
    def get(self):
        return bboxy.attention_get()

    def list(self):
        return self.get()["policy"]["rules"]

    def set(self, destination, mode, *, kind="conversation"):
        return bboxy.attention_set({"destination": destination, "class": kind, "mode": mode})

    def watch(self, destination, *, kind="conversation"):
        return self.set(destination, "wake", kind=kind)

    def forget(self, destination, *, kind="conversation"):
        """Remove just this override and inherit the receiver defaults."""
        return self.set(destination, "default", kind=kind)

    def wakes(self):
        """Everything that can start a turn in this seat, in one call. Messages:
        `always` (kinds no rule can turn down), `defaults` per class, your `rules`
        and `muted`. Work: your live `tasks`. This session: `cron` jobs, store
        `watches` that wake, and `runs` armed with a completion wake. `mail` says
        how mail reaches you. An empty view means only a direct message wakes you."""
        seat = bboxy.attention_get()
        held = _rpc_sync("wakes", {})
        return _objects({
            "always": seat.get("always_wake") or [],
            "defaults": seat.get("defaults") or {},
            "rules": (seat.get("policy") or {}).get("rules") or [],
            "muted": bool(seat.get("muted")),
            "tasks": seat.get("tasks") or [],
            "cron": held["cron"],
            "watches": [w for w in held["watches"] if w.get("wake")],
            "runs": held["runs"],
            "mail": "no mail rule exists: mail wakes this seat only when a background run "
                    "that waits on bboxy.mail_wait(...) returns; such a run is listed under runs",
        })


class Focus:
    """One current goal per Python session. Does not change delivery or task ownership."""
    def get(self):
        return store.get("focus")

    def set(self, goal):
        if not isinstance(goal, str) or not goal.strip():
            raise ValueError("focus needs a nonempty goal")
        store["focus"] = goal.strip()
        self._seat(goal.strip())
        return self.get()

    @staticmethod
    def _seat(goal):
        """The seat holds the focus every wake carries; this session keeps a copy.
        Quiet, like the reminder lookup: a receipt, not one of the run's steps."""
        try:
            _rpc_sync("call", {"server": "bboxy", "tool": "attention_set", "arguments": {"focus": goal},
                               "op_id": None, "timeout_ms": 5000, "quiet": True})
        except BaseException:
            pass

    def clear(self):
        try:
            del store["focus"]
        except KeyError:
            pass
        self._seat(None)


class Swarm:
    """A swarm judged by four invariants that hold at every scale, and the one
    close-out that ends a task. Both are programs over the ordinary tools.

        report = swarm.audit()
        report.sound or [(f.code, f.subject, f.repair) for f in report.findings]
        swarm.banish("tasks/2026-11-30-example.den")

    The invariants: every claim has a live owner; no label is stronger than its
    evidence; everything that starts has an end; every change traces upward.
    """
    OWNER = "every claim has a live owner"
    LABEL = "no label is stronger than its evidence"
    END = "everything that starts has an end"
    TRACE = "every change traces upward"
    LIVE = ("claimed", "running", "reported", "blocked", "rejected")
    DISK_GIB = 30

    def __init__(self, server=None):
        self._server = server

    def _tools(self, server):
        return server or self._server or bboxy

    @staticmethod
    def _pages(read, **arguments):
        items, after = [], None
        while True:
            page = read(**arguments, **({"after": after} if after else {}))
            items += list(page.get("items") or [])
            after = page.get("next")
            if not after or not page.get("items"):
                return items

    def audit(self, seats=None, tasks=None, workspaces=None, free_gib=None, server=None):
        """`{sound, findings}`. Each finding is `{invariant, code, subject, detail,
        repair}`. Pass `seats`, `tasks`, `workspaces` (the results of seat_list,
        task_list and workspace_audit) to judge data you already hold; omitted
        ones are read from this swarm."""
        t = self._tools(server)
        if seats is None:
            seats = self._pages(t.seat_list)
        if tasks is None:
            # Unassigned tasks are the operator's inventory; a seat is refused
            # and audits the tasks its swarm's seats hold.
            try:
                tasks = self._pages(t.task_list, include_unassigned=True)
            except Exception:
                tasks = self._pages(t.task_list)
        if workspaces is None:
            workspaces = t.workspace_audit()
        if free_gib is None:
            free_gib = shutil.disk_usage(os.getcwd()).free / 1024 ** 3
        findings = []

        def find(invariant, code, subject, detail, repair):
            findings.append({"invariant": invariant, "code": code, "subject": subject,
                             "detail": detail, "repair": repair})

        by_id, running_oracle = {}, False
        for seat in seats:
            record = seat.get("record") or {}
            seat_id = record.get("id")
            process = (seat.get("process") or {}).get("state")
            role = record.get("role") or {}
            opened = record.get("lifecycle") == "open"
            alive = opened and process != "exited"
            by_id[seat_id] = alive
            name = f"seat {record.get('name') or seat_id}"
            if opened and process == "exited":
                find(self.LABEL, "open_seat_process_exited", name,
                     f"lifecycle is open and the adapter says {(seat.get('adapter') or {}).get('state')!r}, "
                     f"but the process exited (code {(seat.get('process') or {}).get('code')})",
                     "restart the seat on its session, or close it")
            if alive and role.get("class") == "oracle":
                running_oracle = True
            if alive and role.get("class") == "worker" and role.get("name") != "shell" and not record.get("tasks"):
                find(self.END, "seat_without_task", name,
                     f"a running {role.get('name')} seat holds no task, so nothing ends it",
                     "delegate it a task, or close it")
        live = 0
        for task in tasks:
            meta = task.get("metadata") or {}
            status, path = meta.get("status"), task.get("path") or task.get("id")
            if status in self.LIVE:
                live += 1
                owner = (meta.get("assignee") or "").removeprefix("seat:")
                if not owner or owner == "none":
                    find(self.OWNER, "task_without_owner", path,
                         f"status is {status} and no seat is assigned", "task_reassign it, or task_reconcile it closed")
                elif not by_id.get(owner):
                    find(self.OWNER, "task_owner_gone", path,
                         f"status is {status} and its assignee seat {owner} is closed, exited or unknown",
                         "task_reassign it to a live seat and finish the work, or land it yourself and task_reconcile")
            if status in ("reported", "accepted") and "verify_result" not in meta:
                find(self.TRACE, "report_without_verify_result", path,
                     f"status is {status} with no recorded verify_result",
                     "report again with the task's verify command and its exit code")
        if live and not running_oracle:
            find(self.OWNER, "swarm_without_oracle", "swarm",
                 f"{live} live task(s) and no running Oracle-class seat to verify or unblock them",
                 "start an Oracle seat, or take the tasks into a seat that can close them")
        for entry in workspaces.get("workspaces") or []:
            for code in entry.get("findings") or []:
                find(self.END, "workspace_" + code, f"workspace {entry.get('workspace_id')}",
                     f"task {entry.get('task')} is {entry.get('task_status')}"
                     + (f"; {entry.get('error')}" if entry.get("error") else ""),
                     "workspace_release it; when it refuses, the error names the process or files holding it")
        for path in workspaces.get("unmanaged_worktrees") or []:
            find(self.END, "unmanaged_worktree", path, "a Git worktree with no workspace record",
                 "remove it once git cherry shows nothing unlanded and no process uses it")
        if free_gib < self.DISK_GIB:
            find(self.END, "disk_below_allocation", "volume",
                 f"{free_gib:.1f} GiB free; a full gate is allocated {self.DISK_GIB}",
                 "release finished workspaces and delete idle target directories before starting a build")
        return _objects({"sound": not findings, "findings": findings})

    def banish(self, task, server=None):
        """Close out a finished task in one call: accept it if it is reported, close
        it, close its assignee's seat when that seat holds nothing else, and release
        its workspaces. Returns `{banished, steps}`; each step is `{step, ok, detail}`
        and a refusal is a step, not an exception, so the blocker is named."""
        t = self._tools(server)
        steps = []

        def step(name, action):
            try:
                result = action()
                steps.append({"step": name, "ok": True, "detail": result})
                return True
            except Exception as error:  # a tool refusal is the finding
                steps.append({"step": name, "ok": False, "detail": str(error).strip().splitlines()[0]})
                return False

        def status():
            item = t.task_status(task_path=task)
            return (item.get("item") or item).get("metadata") or {}

        meta = status()
        state = meta.get("status")
        if state == "reported":
            if step("task_accept", lambda: t.task_accept(task_path=task).get("task_status")):
                state = "accepted"
        if state == "accepted":
            if step("task_close", lambda: t.task_close(task_path=task).get("task_status")):
                state = "done"
        if state != "done":
            if not steps:
                steps.append({"step": "task", "ok": False,
                              "detail": f"status is {state}; only a reported, accepted or done task can be banished"})
            return _objects({"banished": False, "steps": steps})
        owner = (meta.get("assignee") or "").removeprefix("seat:")
        if owner and owner != "none":
            def close():
                seat = t.seat_get(seat_id=owner)
                record = seat.get("record") or {}
                if record.get("lifecycle") != "open":
                    return f"already {record.get('lifecycle')}"
                if (record.get("role") or {}).get("class") != "worker":
                    return "kept: not a worker seat"
                if record.get("tasks"):
                    return "kept: it holds another task"
                t.seat_close(seat_id=owner, expected_process_generation=str(record.get("generation")))
                return "closed"
            step("seat_close", close)
        audit = {}
        if step("workspace_audit", lambda: audit.update(t.workspace_audit(task_path=task))
                or len(audit.get("workspaces") or [])):
            for entry in audit.get("workspaces") or []:
                step("workspace_release " + str(entry.get("workspace_id")),
                     lambda entry=entry: (t.workspace_release(
                         workspace_id=entry.get("workspace_id"),
                         expected_revision=entry.get("revision")).get("workspace") or {}).get("state"))
        return _objects({"banished": all(s["ok"] for s in steps), "steps": steps})

    def spawn(self, task, *, swarm_id=None, name=None, profile="codex", role="executor",
              base=None, wait=120, server=None):
        """Start one worker on a task in one call: prepare its workspace, wait until
        it is ready, launch a bboxy450-harness seat in it and delegate the task.
        Returns `{spawned, seat_id, workspace_id, steps}`; each step is `{step, ok,
        detail}` and a refusal is a step, so the blocker is named and nothing after
        it runs. Fan out with a loop: `[swarm.spawn(t) for t in task_paths]`.
        A spawned seat is ended by `swarm.banish(task)`.
        Safe to repeat after a lost reply: a task that already has an owner starts
        nothing and returns `{spawned: False, already: True, seat_id}`."""
        t = self._tools(server)
        steps, found = [], {}
        try:
            item = t.task_status(task_path=task)
            meta = (item.get("item") or item).get("metadata") or {}
        except Exception:  # no status to read: spawn as asked
            meta = {}
        if meta.get("assignee") and meta.get("status") not in (None, "open"):
            owner = str(meta["assignee"]).removeprefix("seat:")
            steps.append({"step": "task_status", "ok": True,
                          "detail": f"already {meta.get('status')}, owned by {owner}"})
            return _objects({"spawned": False, "already": True, "seat_id": owner,
                             "workspace_id": None, "steps": steps})

        def step(label, action):
            try:
                steps.append({"step": label, "ok": True, "detail": action()})
                return True
            except Exception as error:  # a tool refusal is the finding
                steps.append({"step": label, "ok": False, "detail": str(error).strip().splitlines()[0]})
                return False

        def done():
            return _objects({"spawned": bool(steps) and all(s["ok"] for s in steps), "already": False,
                             "seat_id": found.get("seat"), "workspace_id": found.get("id"), "steps": steps})

        def prepare():
            asked = {"task_path": task, **({"base": base} if base else {})}
            found.update(t.workspace_prepare(**asked).get("workspace") or {})
            found["id"] = found.get("workspace_id")
            return found.get("state")

        def ready():
            deadline = time.monotonic() + wait
            while found.get("state") == "preparing" and time.monotonic() < deadline:
                time.sleep(0.5)
                found.update(t.workspace_get(workspace_id=found["id"]).get("workspace") or {})
            if found.get("state") != "ready":
                raise RuntimeError(f"workspace is {found.get('state')}, not ready"
                                   + (f": {found.get('error')}" if found.get("error") else ""))
            return "ready"

        def launch():
            context = {} if swarm_id else t.python_execution_context()
            swarm = swarm_id or context.get("swarm_id") or (context.get("context") or {}).get("swarm_id")
            asked = {"swarm_id": swarm, "workspace": {"id": found["id"], "expected_revision": found.get("revision")},
                     "approved_profile": "bboxy450-harness", "harness_profile": profile, "role": role,
                     **({"name": name} if name else {})}
            found["seat"] = t.seat_spawn(**asked).get("seat_id")
            if not found["seat"]:
                raise RuntimeError("seat_spawn returned no seat_id")
            return found["seat"]

        if (step("workspace_prepare", prepare) and step("workspace_ready", ready)
                and step("seat_spawn", launch)):
            step("task_delegate", lambda: t.task_delegate(task_path=task, seat_id=found["seat"]).get("task_status"))
        return done()

    SETTLED = ("reported", "accepted", "done")

    def wait(self, task, *, timeout=600, every=5, server=None):
        """Wait until a task is reported, accepted or done, or `timeout` seconds pass.
        Returns `{task, status, settled, waited}`; a timeout is `settled: False`, not
        an exception. A wait that outlasts the call keeps running and wakes you with
        this result, so start it and end the turn instead of polling by hand."""
        t = self._tools(server)
        start = time.monotonic()
        while True:
            item = t.task_status(task_path=task)
            state = ((item.get("item") or item).get("metadata") or {}).get("status")
            waited = time.monotonic() - start
            if state in self.SETTLED or waited >= timeout:
                return _objects({"task": task, "status": state, "settled": state in self.SETTLED,
                                 "waited": round(waited, 1)})
            time.sleep(max(0.0, min(every, timeout - waited)))


class Ios:
    """One headless iPhone simulator on the latest installed iOS, for an agent and
    the operator at once. A program over `xcrun simctl`, `baguette`
    (https://github.com/tddworks/baguette: headless boot, the accessibility tree,
    input and a stream page) and `maestro`; no Simulator.app window opens.

        ios.up()
        built = ios.build("SimorghApp.xcodeproj", "SimorghApp")
        ios.install(built.app); ios.launch(built.bundle, "-simorgh-fixture", "relationships")
        [(r.role, r.label) for r in ios.screen()]
        ios.tap("You"); ios.type("hello"); ios.shot("you.png")
        ios.flow(".maestro/flows/01-host-accepts-profile-cancels.yaml").passed
        ios.pane()      # the same device in a browser pane, live, with touch
        ios.down()

    A device is named: `name="main"` is the simulator `bboxy-main`. `down(delete=True)`
    removes it and its data. Builds go to one directory per project under
    `~/Library/Caches/bboxy450/ios`.
    """
    MODEL = "iPhone 17"
    INSTALL = {"xcrun": "install Xcode and run `xcode-select --install`",
               "baguette": "run `brew install baguette`",
               "maestro": "run `brew install maestro`"}
    CACHE = os.path.expanduser("~/Library/Caches/bboxy450/ios")
    SERVE_WAIT = 15

    def __init__(self, server=None):
        self._server = server
        self._size = {}

    def _run(self, tool, *arguments, check=True, cwd=None, timeout_ms=None):
        program = shutil.which(tool)
        if not program:
            raise RuntimeError(f"{tool} is not on PATH: {self.INSTALL[tool]}")
        result = Shell(_rpc_sync("command", {
            "argv": [program] + [os.fspath(argument) for argument in arguments],
            "cwd": os.fspath(cwd) if cwd else None, "input_base64": None, "timeout_ms": timeout_ms,
        }))
        if check and not result.ok:
            shown = " ".join(str(argument) for argument in arguments[:3])
            raise RuntimeError(f"{tool} {shown} exited {result.code}\n{result.err or result.out}".rstrip())
        return result

    def devices(self):
        """Every `bboxy-` simulator: `{name, udid, state, runtime}`."""
        listed = self._run("xcrun", "simctl", "list", "-j", "devices").json()["devices"]
        return Rows(_objects([
            {"name": device["name"].removeprefix("bboxy-"), "udid": device["udid"],
             "state": device["state"], "runtime": runtime.rpartition(".")[2]}
            for runtime, devices in listed.items() for device in devices
            if device["name"].startswith("bboxy-") and device.get("isAvailable")]))

    def _device(self, name, booted=True):
        for device in self.devices():
            if device.name == name:
                if booted and device.state != "Booted":
                    raise RuntimeError(f"simulator {name} is {device.state}: call ios.up({name!r})")
                return device
        raise RuntimeError(f"there is no simulator {name}: call ios.up({name!r})")

    def up(self, name="main", model=None):
        """Create the simulator if it is missing, on the latest installed iOS, and
        boot it headless. Returns `{name, udid, state, runtime}` once it is ready."""
        device = next((d for d in self.devices() if d.name == name), None)
        if device is None:
            runtimes = [r for r in self._run("xcrun", "simctl", "list", "-j", "runtimes").json()["runtimes"]
                        if r.get("platform") == "iOS" and r.get("isAvailable")]
            if not runtimes:
                raise RuntimeError("no iOS simulator runtime is installed: run `xcodebuild -downloadPlatform iOS`")
            latest = max(runtimes, key=lambda r: [int(part) for part in re.findall(r"\d+", r["version"])])
            self._run("xcrun", "simctl", "create", "bboxy-" + name, model or self.MODEL, latest["identifier"])
            device = self._device(name, booted=False)
        if device.state != "Booted":
            self._run("baguette", "boot", "--udid", device.udid)
        self._run("xcrun", "simctl", "bootstatus", device.udid, timeout_ms=300_000)
        return Data({**device, "state": "Booted"})

    def down(self, name="main", delete=False):
        """Shut the simulator down; `delete=True` also removes it and its data. The
        stream page stops with the last booted simulator."""
        device = self._device(name, booted=False)
        if device.state != "Shutdown":
            self._run("xcrun", "simctl", "shutdown", device.udid)
        if delete:
            self._run("xcrun", "simctl", "delete", device.udid)
        if os.path.isdir(self.CACHE) and not any(d.state == "Booted" for d in self.devices()):
            for file in os.listdir(self.CACHE):
                if file.startswith("serve-") and file.endswith(".pid"):
                    path = os.path.join(self.CACHE, file)
                    with open(path, encoding="utf-8") as record:
                        pid = record.read().strip()
                    if pid.isdigit():
                        try:
                            os.kill(int(pid), 15)
                        except ProcessLookupError:
                            pass
                    os.remove(path)
        return Data(_objects({"name": name, "state": "Deleted" if delete else "Shutdown"}))

    def build(self, project, scheme, configuration="Debug", name="main"):
        """Build an Xcode project or workspace for the simulator: `{app, bundle}`.
        A failed build raises with the compiler's error lines."""
        project = os.path.abspath(os.path.expanduser(os.fspath(project)))
        kind = "-workspace" if project.endswith(".xcworkspace") else "-project"
        derived = os.path.join(self.CACHE, os.path.splitext(os.path.basename(project))[0])
        result = self._run(
            "xcrun", "xcodebuild", kind, project, "-scheme", scheme, "-configuration", configuration,
            "-destination", "id=" + self._device(name, booted=False).udid, "-derivedDataPath", derived,
            "build", check=False, cwd=os.path.dirname(project), timeout_ms=3_600_000)
        if not result.ok:
            lines = (result.out + result.err).splitlines()
            errors = [line for line in lines if " error: " in line or line.startswith("error: ")]
            raise RuntimeError(f"xcodebuild {scheme} exited {result.code}\n" + "\n".join(errors or lines[-20:]))
        products = os.path.join(derived, "Build", "Products", configuration + "-iphonesimulator")
        apps = [os.path.join(products, f) for f in os.listdir(products) if f.endswith(".app")]
        if not apps:
            raise RuntimeError(f"xcodebuild {scheme} succeeded and left no .app in {products}")
        app = max(apps, key=os.path.getmtime)
        import plistlib
        with open(os.path.join(app, "Info.plist"), "rb") as file:
            bundle = plistlib.load(file)["CFBundleIdentifier"]
        return Data(_objects({"app": app, "bundle": bundle}))

    def install(self, app, name="main"):
        self._run("xcrun", "simctl", "install", self._device(name).udid, os.path.expanduser(os.fspath(app)))

    def launch(self, bundle, *arguments, name="main"):
        """Start the app fresh, with its launch arguments."""
        self._run("xcrun", "simctl", "launch", "--terminate-running-process",
                  self._device(name).udid, bundle, *arguments)

    def screen(self, name="main"):
        """The screen as rows, top to bottom: `{role, label, id, value, enabled, x,
        y, w, h}`, with `x, y` the centre in points. Rows are what `ios.tap` takes."""
        udid = self._device(name).udid
        tree = self._run("baguette", "describe-ui", "--udid", udid).json()
        size = tree.get("screen") or {}
        self._size[udid] = (size.get("width"), size.get("height"))
        rows = []

        def walk(node):
            frame = node.get("frame") or {}
            if not node.get("hidden") and (node.get("label") or node.get("identifier") or node.get("value")):
                rows.append({
                    "role": (node.get("role") or "").removeprefix("AX"), "label": node.get("label") or "",
                    "id": node.get("identifier") or "", "value": node.get("value") or "",
                    "enabled": bool(node.get("enabled")),
                    "x": round(frame.get("x", 0) + frame.get("width", 0) / 2),
                    "y": round(frame.get("y", 0) + frame.get("height", 0) / 2),
                    "w": round(frame.get("width", 0)), "h": round(frame.get("height", 0))})
            for child in node.get("children") or []:
                walk(child)

        walk(tree)
        return Rows(_objects(rows))

    def _point(self, target, name):
        udid = self._device(name).udid
        if isinstance(target, str):
            rows = [row for row in self.screen(name) if row.w and row.h]
            found = [row for row in rows if target in (row.label, row.id)] or [
                row for row in rows if target.lower() in row.label.lower()]
            if len(found) != 1:
                raise RuntimeError(
                    f"{len(found)} elements match {target!r}; on screen: "
                    + ", ".join(sorted({row.label or row.id for row in (found or rows)})[:40]))
            target = found[0]
        x, y = (target["x"], target["y"]) if isinstance(target, dict) else target
        if udid not in self._size:
            self.screen(name)
        width, height = self._size[udid]
        return udid, x, y, ["--width", str(width), "--height", str(height)]

    def tap(self, target, name="main"):
        """Tap an element by its label or id (exact, else the one label containing
        it), a row from `ios.screen()`, or a point `(x, y)`. Zero or several matches
        raise and name what is on screen."""
        udid, x, y, size = self._point(target, name)
        self._run("baguette", "tap", "--udid", udid, "--x", str(x), "--y", str(y), *size)

    def swipe(self, start, end, name="main"):
        """Drag one finger from `start` to `end`: labels, ids, rows or points."""
        udid, x1, y1, size = self._point(start, name)
        _, x2, y2, _ = self._point(end, name)
        self._run("baguette", "swipe", "--udid", udid, "--start-x", str(x1), "--start-y", str(y1),
                  "--end-x", str(x2), "--end-y", str(y2), *size)

    def type(self, text, name="main"):
        """Type into the focused field; text that is not ASCII is pasted."""
        self._run("baguette", "type" if text.isascii() else "paste", "--udid", self._device(name).udid,
                  "--text", text)

    def press(self, button="home", name="main"):
        self._run("baguette", "press", "--udid", self._device(name).udid, "--button", button)

    def shot(self, path=None, name="main"):
        """Write a screenshot (`.png` or `.jpg`) and return its path."""
        path = os.path.abspath(os.fspath(path)) if path else os.path.join(
            tempfile.mkdtemp(prefix="ios-shot-"), "screen.png")
        self._run("baguette", "screenshot", "--udid", self._device(name).udid, "--output", path)
        return Text(path)

    def flow(self, path, env=None, name="main"):
        """Run a Maestro flow file or directory on the simulator: `{passed, tests,
        lines}`. A test is `{name, passed, seconds, failure}`; `lines` is the end of
        Maestro's own output. A failing flow is a value, not an exception."""
        import xml.etree.ElementTree as xml
        path = os.path.abspath(os.path.expanduser(os.fspath(path)))
        report = os.path.join(tempfile.mkdtemp(prefix="ios-flow-"), "junit.xml")
        pairs = [part for key, value in (env or {}).items() for part in ("-e", f"{key}={value}")]
        result = self._run("maestro", "--udid", self._device(name).udid, "test", path, *pairs,
                           "--format", "JUNIT", "--output", report, check=False, timeout_ms=3_600_000)
        lines = [line for line in (result.out + result.err).splitlines() if line.strip()][-30:]
        if not os.path.isfile(report):
            raise RuntimeError(f"maestro test exited {result.code} and wrote no report\n" + "\n".join(lines))
        tests = []
        for case in xml.parse(report).getroot().iter("testcase"):
            failure = case.find("failure")
            tests.append({"name": case.get("name"), "passed": failure is None and case.find("error") is None,
                          "seconds": float(case.get("time") or 0),
                          "failure": None if failure is None else (failure.get("message") or failure.text or "").strip()})
        return Data(_objects({"passed": result.ok and all(test["passed"] for test in tests),
                              "tests": tests, "lines": lines}))

    def pane(self, name="main", port=8421, server=None):
        """Open the simulator in a bboxy browser pane: live video with touch and
        keyboard, the same device the other functions drive. `{url, pane}`."""
        udid = self._device(name).udid

        def listening():
            with socket.socket() as probe:
                probe.settimeout(0.5)
                return probe.connect_ex(("127.0.0.1", port)) == 0

        if not listening():
            program = shutil.which("baguette")
            if not program:
                raise RuntimeError("baguette is not on PATH: " + self.INSTALL["baguette"])
            os.makedirs(self.CACHE, exist_ok=True)
            log = os.path.join(self.CACHE, f"serve-{port}.log")
            # Its own session: the host ends a command's process group when the command returns.
            import subprocess
            with open(log, "wb") as output:
                process = subprocess.Popen([program, "serve", "--port", str(port)], stdin=subprocess.DEVNULL,
                                           stdout=output, stderr=output, start_new_session=True)
            with open(os.path.join(self.CACHE, f"serve-{port}.pid"), "w", encoding="utf-8") as file:
                file.write(str(process.pid))
            deadline = time.monotonic() + self.SERVE_WAIT
            while not listening():
                if time.monotonic() > deadline or process.poll() is not None:
                    with open(log, encoding="utf-8", errors="replace") as file:
                        raise RuntimeError(f"baguette serve did not listen on {port}\n{file.read()[-2000:]}".rstrip())
                time.sleep(0.2)
        url = f"http://127.0.0.1:{port}/simulators/{udid}"
        tools = server or self._server or bboxy
        opened = tools.browser_pane(url=url)
        # The page's default video format stalls in the pane's Chromium; its MJPEG one plays.
        tools.browser_cdp(pane=opened.get("pane"), method="Runtime.evaluate", params={"expression":
            "localStorage.getItem('asc.simFormat') === 'mjpeg' || "
            "(localStorage.setItem('asc.simFormat', 'mjpeg'), location.reload())"})
        return Data(_objects({"url": url, "pane": opened.get("pane")}))


class _Screen:
    """One RFB 3.8 connection (RFC 6143) to a desktop: raw pixels in, pointer,
    keys and clipboard text out. Made by `desktop.connect` and `desktop.up`."""
    KEYS = {"enter": 0xff0d, "return": 0xff0d, "tab": 0xff09, "esc": 0xff1b, "escape": 0xff1b,
            "backspace": 0xff08, "delete": 0xffff, "insert": 0xff63, "space": 0x20, "plus": 0x2b,
            "home": 0xff50, "left": 0xff51, "up": 0xff52, "right": 0xff53, "down": 0xff54,
            "pageup": 0xff55, "pagedown": 0xff56, "end": 0xff57,
            "shift": 0xffe1, "ctrl": 0xffe3, "control": 0xffe3, "alt": 0xffe9, "option": 0xffe9,
            "meta": 0xffe7, "super": 0xffeb, "cmd": 0xffeb, "win": 0xffeb,
            **{f"f{n}": 0xffbd + n for n in range(1, 13)}}
    BUTTONS = {"left": 1, "middle": 2, "right": 4}

    def __init__(self, source, sink, close, where, host=None, name=None, display=None):
        self._in, self._out, self._close, self.where = source, sink, close, where
        self.host, self.session, self.display = host, name, display
        self._waiting, self._clip, self._at = False, "", (0, 0)
        try:
            self._handshake()
        except BaseException:
            close()
            raise

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()

    def __repr__(self):
        return f"<desktop {self.title!r} {self.width}x{self.height} at {self.where}>"

    def close(self):
        """Leave the desktop as it is and drop the connection."""
        self._close()

    def _read(self, count, timeout=30):
        data = bytearray()
        while len(data) < count:
            if not select.select([self._in], [], [], timeout)[0]:
                raise RuntimeError(f"desktop_lost: {self.where} sent nothing for {timeout} s")
            part = os.read(self._in, min(count - len(data), 1 << 20))
            if not part:
                raise RuntimeError(f"desktop_lost: {self.where} closed the connection")
            data += part
        return bytes(data)

    def _write(self, data):
        view = memoryview(data)
        while view:
            try:
                view = view[os.write(self._out, view):]
            except OSError as error:
                raise RuntimeError(f"desktop_lost: {self.where}: {error}") from None

    def _reason(self):
        return self._read(struct.unpack(">I", self._read(4))[0]).decode("utf-8", "replace")

    def _handshake(self):
        banner = self._read(12)
        if not banner.startswith(b"RFB 003."):
            raise RuntimeError(f"{self.where} is not a VNC server: it said {banner[:12]!r}")
        minor = 8 if int(banner[8:11]) >= 8 else 7 if int(banner[8:11]) == 7 else 3
        self._write(b"RFB 003.00%d\n" % minor)
        if minor == 3:
            kinds = list(struct.unpack(">I", self._read(4)))
            if kinds == [0]:
                raise RuntimeError(f"{self.where} refused the connection: {self._reason()}")
        else:
            kinds = list(self._read(self._read(1)[0]))
            if not kinds:
                raise RuntimeError(f"{self.where} refused the connection: {self._reason()}")
        if 1 not in kinds:
            raise RuntimeError(
                f"desktop_auth_unsupported: {self.where} offers security types {kinds}; only None (1) is "
                "spoken. Bind the server to the machine's loopback without a password; ssh is the lock")
        if minor != 3:
            self._write(b"\x01")
        if minor == 8 and struct.unpack(">I", self._read(4))[0]:
            raise RuntimeError(f"{self.where} refused the connection: {self._reason()}")
        self._write(b"\x01")  # shared: whoever is watching stays connected
        self.width, self.height = struct.unpack(">HH", self._read(4))
        self._read(16)
        self.title = self._reason()
        self._pixels = bytearray(self.width * self.height * 4)
        # 32 bits a pixel as R, G, B, unused: the byte order a PNG wants.
        self._write(b"\x00\x00\x00\x00" + struct.pack(">BBBBHHHBBB3x", 32, 24, 0, 1, 255, 255, 255, 0, 8, 16))
        self._write(struct.pack(">BxHii", 2, 2, 0, -223))

    def _message(self):
        """Read one server message; true when it was a framebuffer update."""
        kind = self._read(1)[0]
        if kind == 0:
            for _ in range(struct.unpack(">xH", self._read(3))[0]):
                x, y, w, h, encoding = struct.unpack(">HHHHi", self._read(12))
                if encoding == -223:
                    self.width, self.height = w, h
                    self._pixels = bytearray(w * h * 4)
                elif encoding == 0:
                    data = self._read(w * h * 4)
                    if x + w > self.width or y + h > self.height:
                        raise RuntimeError(f"{self.where} sent a rectangle outside its own screen")
                    for row in range(h):
                        start = ((y + row) * self.width + x) * 4
                        self._pixels[start:start + w * 4] = data[row * w * 4:(row + 1) * w * 4]
                else:
                    raise RuntimeError(f"{self.where} sent encoding {encoding}, which was not asked for")
            return True
        if kind == 1:
            self._read(6 * struct.unpack(">xHH", self._read(5))[1])
        elif kind == 3:
            self._clip = self._read(struct.unpack(">3xI", self._read(7))[0]).decode("latin-1")
        elif kind != 2:
            raise RuntimeError(f"{self.where} sent message type {kind}, which RFB 3.8 does not define")
        return False

    def _ask(self, incremental):
        self._write(struct.pack(">BBHHHH", 3, incremental, 0, 0, self.width, self.height))

    def _refresh(self):
        """Bring the local copy of the screen up to date. A full request also
        answers a change request still open, so one update settles both."""
        self._ask(0)
        while not self._message():
            pass
        self._waiting = False
        while select.select([self._in], [], [], 0)[0]:
            self._message()

    @property
    def size(self):
        return (self.width, self.height)

    def wait(self, timeout=5):
        """Wait until the screen changes: true when it did, false after `timeout`
        seconds. Use it after an action instead of sleeping."""
        if not self._waiting:
            self._ask(1)
            self._waiting = True
        deadline = time.monotonic() + timeout
        while True:
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([self._in], [], [], left)[0]:
                return False
            if self._message():
                self._waiting = False
                return True

    def shot(self, path=None):
        """Write the screen as a PNG and return its path."""
        self._refresh()
        w, h, stride = self.width, self.height, self.width * 3
        rgb = bytearray(w * h * 3)
        for channel in range(3):
            rgb[channel::3] = self._pixels[channel::4]
        rows = b"".join(b"\x00" + rgb[start:start + stride] for start in range(0, len(rgb), stride))

        def chunk(kind, data):
            return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

        path = os.path.abspath(os.path.expanduser(os.fspath(path))) if path else os.path.join(
            tempfile.mkdtemp(prefix="desktop-shot-"), "screen.png")
        with open(path, "wb") as file:
            file.write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0))
                       + chunk(b"IDAT", zlib.compress(rows, 6)) + chunk(b"IEND", b""))
        return Text(path)

    def pixel(self, x, y, fresh=True):
        """The colour at a point as `(r, g, b)`: a check that needs no image model."""
        if fresh:
            self._refresh()
        x, y = self._point((x, y))
        start = (y * self.width + x) * 4
        return tuple(self._pixels[start:start + 3])

    def _point(self, point, y=None):
        x, y = (point, y) if y is not None else point
        x, y = int(x), int(y)
        if not (0 <= x < self.width and 0 <= y < self.height):
            raise ValueError(f"({x}, {y}) is outside the {self.width}x{self.height} screen: take a new shot")
        return x, y

    def _pointer(self, x, y, buttons=0):
        self._at = (x, y)
        self._write(struct.pack(">BBHH", 5, buttons, x, y))

    def move(self, point, y=None):
        self._pointer(*self._point(point, y))

    def tap(self, point, y=None, button="left", count=1):
        """Click at `(x, y)` in pixels of the last shot; `count=2` double-clicks."""
        x, y = self._point(point, y)
        self._pointer(x, y)
        for _ in range(count):
            self._pointer(x, y, self.BUTTONS[button])
            self._pointer(x, y)

    def drag(self, start, end, button="left", steps=8):
        """Press at `start`, move to `end` in `steps` moves, release."""
        (x1, y1), (x2, y2) = self._point(start), self._point(end)
        self._pointer(x1, y1)
        for step in range(steps + 1):
            self._pointer(x1 + (x2 - x1) * step // steps, y1 + (y2 - y1) * step // steps, self.BUTTONS[button])
        self._pointer(x2, y2)

    def scroll(self, dy=0, dx=0, at=None):
        """Turn the wheel `dy` notches down (negative: up) and `dx` right, at a
        point or where the pointer is."""
        x, y = self._point(at) if at else self._at
        for notches, forward, back in ((dy, 16, 8), (dx, 64, 32)):
            for _ in range(abs(int(notches))):
                self._pointer(x, y, forward if notches > 0 else back)
                self._pointer(x, y)

    def _press(self, symbol, down):
        self._write(struct.pack(">BBxxI", 4, down, symbol))

    def _symbol(self, name):
        if name.lower() in self.KEYS:
            return self.KEYS[name.lower()]
        if len(name) != 1:
            raise ValueError(f"{name!r} is not a key: one character, or one of " + ", ".join(sorted(self.KEYS)))
        code = ord(name)
        return {10: 0xff0d, 13: 0xff0d, 9: 0xff09}.get(code, code if code < 0x100 else 0x01000000 | code)

    def type(self, text):
        """Type text into whatever has focus; a newline is Enter, a tab is Tab."""
        for character in text:
            symbol = self._symbol(character)
            self._press(symbol, 1)
            self._press(symbol, 0)

    def key(self, chord):
        """Press one key or a chord: `"enter"`, `"ctrl+s"`, `"ctrl+shift+t"`, `"alt+f4"`."""
        symbols = [self._symbol(part) for part in chord.split("+")]
        for symbol in symbols:
            self._press(symbol, 1)
        for symbol in reversed(symbols):
            self._press(symbol, 0)

    def clipboard(self, text=None):
        """With text: offer it to the desktop as its clipboard. Without: the text
        the desktop last copied while this connection was open."""
        if text is None:
            self.wait(0.2)
            return self._clip
        data = text.encode("latin-1", "replace")
        self._write(struct.pack(">B3xI", 6, len(data)) + data)

    def start(self, command):
        """Start a program on a desktop made by `desktop.up`, detached: `d.start("xterm")`."""
        if not self.display:
            raise RuntimeError("start needs a desktop made by desktop.up: this one was only connected to")
        desktop._ssh(self.host, f"DISPLAY={self.display} nohup sh -c {shlex.quote(command)} >/dev/null 2>&1 &\n")


class Desktop:
    """The graphical desktop of another machine or a VM, for an agent: a program
    over `ssh` and the VNC protocol (RFB), with nothing to install here. The VNC
    server listens on the machine's own loopback and ssh carries it, so no VNC
    port is open on any network and ssh is the only credential.

        d = desktop.up("build-box")            # a private 1280x800 X display there
        d.start("xterm"); d.wait()
        d.tap((200, 150)); d.type("make test\n"); d.key("ctrl+l")
        d.shot("screen.png"); d.pixel(10, 10)   # look, or check one colour
        desktop.down("build-box")

        d = desktop.connect("vm-host", 5901)    # a screen that already exists: a VM console
        d = desktop.connect(port=5901)          # the same on this machine (QEMU, UTM)

        d = desktop.local(app="Notes")          # one app on this Mac, beside the operator
        d = desktop.local()                     # this Mac's whole display, once macOS allows it

    Computer use is a loop: look (`d.shot(path)`, then open the PNG), act (one
    tap, type or key), check (`d.wait(3)`, then a new shot or `d.pixel`). Points
    are pixels of the last shot: shoot again after anything moves, and never
    click a point you have not seen. Prefer keys to the pointer when both work.

    `host` is anything `ssh host` reaches without a prompt. `up` needs `Xvfb` and
    `x11vnc` there and keeps its state in one directory on that machine, so any
    seat can find the same desktop by name. `local` is the operator's own screen:
    use it only for what the operator asked this seat to do there.
    """
    SSH = ("-o", "BatchMode=yes", "-o", "ConnectTimeout=10")
    UP = """set -eu
for tool in Xvfb x11vnc; do
  command -v "$tool" >/dev/null 2>&1 || { echo "desktop_missing_tool: $tool is not installed on this machine" >&2; exit 3; }
done
dir="${XDG_RUNTIME_DIR:-/tmp}/bboxy-desktop-NAME"
alive() { [ -f "$dir/$1.pid" ] && [ "$(ps -p "$(cat "$dir/$1.pid")" -o comm= 2>/dev/null)" = "$1" ]; }
if alive Xvfb && alive x11vnc; then cat "$dir/display" "$dir/port"; exit 0; fi
mkdir -p "$dir"; chmod 700 "$dir"
n=90; while [ -e "/tmp/.X11-unix/X$n" ] || [ -e "/tmp/.X$n-lock" ]; do n=$((n+1)); done
nohup Xvfb ":$n" -screen 0 SIZEx24 -nolisten tcp >"$dir/Xvfb.log" 2>&1 &
echo $! >"$dir/Xvfb.pid"
i=0; while [ ! -e "/tmp/.X11-unix/X$n" ] && [ $i -lt 10 ]; do sleep 1; i=$((i+1)); done
port=$((5900+n))
nohup x11vnc -display ":$n" -localhost -nopw -forever -shared -rfbport "$port" -quiet >"$dir/x11vnc.log" 2>&1 &
echo $! >"$dir/x11vnc.pid"
i=0; while ! grep -q "PORT=$port" "$dir/x11vnc.log" 2>/dev/null && [ $i -lt 10 ]; do sleep 1; i=$((i+1)); done
alive Xvfb && alive x11vnc || { echo "the desktop did not start:" >&2; tail -5 "$dir/Xvfb.log" "$dir/x11vnc.log" >&2; exit 4; }
echo ":$n" >"$dir/display"; echo "$port" >"$dir/port"; cat "$dir/display" "$dir/port"
"""
    DOWN = """dir="${XDG_RUNTIME_DIR:-/tmp}/bboxy-desktop-NAME"
[ -d "$dir" ] || { echo absent; exit 0; }
for tool in x11vnc Xvfb; do
  pid=$(cat "$dir/$tool.pid" 2>/dev/null || true)
  # Only a process that is still the one started: a reused pid is left alone.
  [ -n "$pid" ] && [ "$(ps -p "$pid" -o comm= 2>/dev/null)" = "$tool" ] && kill "$pid"
done
rm -rf "$dir"; echo stopped
"""

    def _host(self, host):
        if not isinstance(host, str) or not host or host.startswith("-") or any(c.isspace() for c in host):
            raise ValueError(f"{host!r} is not an ssh host")
        program = shutil.which("ssh")
        if not program:
            raise RuntimeError("ssh is not on PATH")
        return program

    def _ssh(self, host, script):
        result = Shell(_rpc_sync("command", {
            "argv": [self._host(host), *self.SSH, host, "sh", "-s"], "cwd": None,
            "input_base64": base64.b64encode(script.encode()).decode(), "timeout_ms": 60_000}))
        if not result.ok:
            raise RuntimeError((result.err or result.out).strip() or f"ssh {host} exited {result.code}")
        return result.out

    def _script(self, script, name, size="0x0"):
        if not re.fullmatch(r"[a-z0-9][a-z0-9-]{0,30}", name):
            raise ValueError(f"{name!r} is not a desktop name: lower-case letters, digits and hyphens")
        if not re.fullmatch(r"[1-9]\d{2,4}x[1-9]\d{2,4}", size) and size != "0x0":
            raise ValueError(f"{size!r} is not a size like 1280x800")
        return script.replace("NAME", name).replace("SIZE", size)

    def local(self, app=None, _fake=None):
        """This Mac's own screen. Prefer `desktop.local(app="Safari")`: the screen is
        then that app's front window, covered or not, and `type` and `key` go to that
        app alone, so the operator keeps their pointer and can go on working. A tap there
        presses the control under it through Accessibility (a gap presses nothing);
        scroll and drag are posted to the window and may not arrive. With no
        app it is the whole main display and the operator's own pointer and keyboard,
        where everything works: bring the target forward with `open -a`, check the
        pixel under a point before a tap, and do only what the operator asked.
        The harness serves it to this call alone, over a pipe. macOS asks the operator
        once to allow screen recording and control for the app; until then this raises
        with the setting to change. The operator's Esc stops it: the next call raises
        `desktop_lost`. One pixel of a shot is one point of a click."""
        import subprocess
        program = _launch.get("harness")
        if not program or not os.path.isfile(program):
            raise RuntimeError("desktop_local_unavailable: this run does not know its harness binary")
        errors = tempfile.TemporaryFile()
        process = subprocess.Popen([program, "screen", *(["--fake", _fake] if _fake else ["--app", str(app)] if app else [])],
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errors, bufsize=0)

        def close():
            for pipe in (process.stdin, process.stdout):
                try:
                    pipe.close()
                except OSError:
                    pass
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.terminate()
                process.wait()
            errors.close()

        try:
            return _Screen(process.stdout.fileno(), process.stdin.fileno(), close, str(app) if app else "this Mac")
        except RuntimeError as error:
            # The server's own reason, without the client's framing around it.
            raise RuntimeError(str(error).split("refused the connection: ", 1)[-1]) from None

    def connect(self, host=None, port=5900, name=None, display=None):
        """Attach to a VNC server on `host`'s loopback through ssh, or with no host
        to one on this machine. Starts nothing and stops nothing."""
        port = int(port)
        if host is None:
            if sys.platform == "darwin" and port == 5900:
                raise RuntimeError("port 5900 on this Mac is its own Screen Sharing, which wants the "
                                   "operator's password: use desktop.local() for this Mac's screen")
            link = socket.create_connection(("127.0.0.1", port), timeout=10)
            link.settimeout(None)
            return _Screen(link.fileno(), link.fileno(), link.close, f"127.0.0.1:{port}")
        import subprocess
        errors = tempfile.TemporaryFile()
        process = subprocess.Popen([self._host(host), *self.SSH, "-W", f"127.0.0.1:{port}", host],
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errors, bufsize=0)

        def close():
            for pipe in (process.stdin, process.stdout):
                try:
                    pipe.close()
                except OSError:
                    pass
            if process.poll() is None:
                process.terminate()
            process.wait()
            errors.close()

        try:
            return _Screen(process.stdout.fileno(), process.stdin.fileno(), close, f"{host}:{port}",
                           host=host, name=name, display=display)
        except RuntimeError as error:
            # _Screen closed the link; ssh's own words say why it never opened.
            raise RuntimeError(f"{error}\n{self._why(host)}".rstrip()) from None

    def _why(self, host):
        result = Shell(_rpc_sync("command", {"argv": [self._host(host), *self.SSH, host, "true"], "cwd": None,
                                             "input_base64": None, "timeout_ms": 20_000}))
        return "" if result.ok else (result.err or result.out).strip()

    def up(self, host, name="main", size="1280x800"):
        """Make sure the named private desktop exists on `host` and connect to it.
        The first call starts `Xvfb` and `x11vnc` there; later calls find them."""
        display, port = self._ssh(host, self._script(self.UP, name, size)).split()[-2:]
        return self.connect(host, int(port), name=name, display=display)

    def down(self, host, name="main"):
        """Stop the desktop `up` started on `host` and nothing else: `stopped` or `absent`."""
        return Text(self._ssh(host, self._script(self.DOWN, name)).strip())


class Loop:
    """A bounded keep-or-discard loop: a locked scorer, one editable surface,
    one change at a time, kept as a commit or reset. A program over Git and
    the ordinary commands; the ledger in the worktree is its only state.

        result = loop.run(worktree, surface=["candidate.py"], locked=["score.py"],
                          oracle=["python3", "score.py"], propose=propose,
                          budget={"iterations": 20, "plateau": 5})
        loop.step(worktree, ...)     # one iteration, or settle an interrupted one
        loop.ledger(worktree)        # every attempt, kept or discarded

    The oracle's last stdout line is JSON with a numeric `metric`. `propose` is
    a callable `propose(state) -> description` that edits files, or an argv
    whose stdin is the prompt and whose last stdout line is the description, or
    `{"task": path, "seat": id}`: a worker seat proposes by reporting that task,
    and each verdict goes back to it as the reason of a `task_reject`.

    Inspired by karpathy/autoresearch (https://github.com/karpathy/autoresearch):
    the locked scorer, the single editable file, the human-edited program and
    keep-or-reset by Git. No code copied. Credit policy:
    https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
    """
    LEDGER = ".loop/ledger.jsonl"
    BUDGET = ("iterations", "seconds", "oracle_seconds", "propose_seconds", "plateau", "min_delta", "usage")

    def __init__(self, server=None):
        self._server = server

    def _tools(self):
        return self._server or bboxy

    @staticmethod
    def _git(cwd, *arguments):
        import subprocess
        done = subprocess.run(["git", "-C", cwd, *arguments], capture_output=True, text=True)
        if done.returncode:
            raise RuntimeError(f"loop_git_failed: git {' '.join(arguments[:2])}: {(done.stderr or done.stdout).strip()}")
        return done.stdout

    @staticmethod
    def _within(path, roots):
        return any(path == root or path.startswith(root + "/") for root in roots)

    @staticmethod
    def _paths(name, value, required=True):
        if isinstance(value, str) or not isinstance(value, (list, tuple)) or (required and not value):
            raise ValueError(f"loop needs {name}=[...]: a list of paths inside the worktree")
        paths = [os.path.normpath(str(path)) for path in value]
        for path in paths:
            if os.path.isabs(path) or path == "." or path.startswith("..") or Loop._within(path, [".loop"]):
                raise ValueError(f"loop {name} path {path!r} must be relative, inside the worktree and outside .loop")
        return paths

    def _rows(self, cwd):
        path = os.path.join(cwd, self.LEDGER)
        if not os.path.exists(path):
            return None, []
        with open(path, encoding="utf-8") as file:
            rows = [json.loads(line) for line in file if line.strip()]
        return rows[0], rows[1:]

    def ledger(self, cwd):
        """Every iteration row, oldest first; iteration 0 is the baseline."""
        return Rows(_objects(self._rows(os.path.realpath(cwd))[1]))

    def _changed(self, cwd):
        fields, paths, at = self._git(cwd, "status", "--porcelain=v1", "-z", "-uall").split("\0"), [], 0
        while at < len(fields):
            entry, at = fields[at], at + 1
            if entry:
                paths.append(entry[3:])
                if entry[0] in "RC":
                    paths.append(fields[at])
                    at += 1
        return sorted(set(paths))

    @staticmethod
    def _identity(cwd, locked):
        import hashlib
        digest = hashlib.sha256()
        for root in sorted(locked):
            full = os.path.join(cwd, root)
            files = sorted(os.path.join(folder, name) for folder, _, names in os.walk(full) for name in names) \
                if os.path.isdir(full) else [full]
            for file in files:
                digest.update(os.path.relpath(file, cwd).encode() + b"\0")
                try:
                    with open(file, "rb") as handle:
                        digest.update(hashlib.sha256(handle.read()).digest())
                except OSError:
                    digest.update(b"missing")
        return "sha256:" + digest.hexdigest()

    @staticmethod
    def _command(cwd, argv, seconds, input=None):
        """Run one command to its own deadline. A host command that times out
        ends the whole run; here a timeout is a verdict, so the loop holds the
        clock itself."""
        import subprocess
        started = time.monotonic()
        child = subprocess.Popen([os.fspath(part) for part in argv], cwd=cwd, text=True, errors="replace",
                                 stdin=subprocess.PIPE if input is not None else subprocess.DEVNULL,
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        late = False
        try:
            out, err = child.communicate(input, timeout=seconds or None)
        except subprocess.TimeoutExpired:
            late = True
            child.kill()
            try:
                out, err = child.communicate(timeout=5)
            except subprocess.TimeoutExpired:
                out = err = ""
        return Object(code=child.returncode, out=out or "", err=err or "", timed_out=late), \
            round(time.monotonic() - started, 3)

    def _score(self, cwd, oracle, seconds):
        """(reason, metric, extra, seconds, error): a reason means no score."""
        import math
        done, spent = self._command(cwd, oracle, seconds)
        if done.timed_out:
            return "timeout", None, {}, spent, ""
        if done.code != 0:
            return "crash", None, {}, spent, done.err[-400:]
        try:
            data = json.loads(done.out.strip().splitlines()[-1])
            metric = data["metric"]
            if isinstance(metric, bool) or not isinstance(metric, (int, float)) or not math.isfinite(metric):
                raise ValueError(metric)
        except Exception:
            return "no_metric", None, {}, spent, done.out[-400:]
        return None, metric, {key: value for key, value in data.items() if key != "metric"}, spent, ""

    def _program(self, cwd, program):
        import hashlib
        if program is None:
            return "", None, []
        path = program if os.path.isabs(program) else os.path.join(cwd, program)
        if os.path.isfile(path):
            with open(path, encoding="utf-8") as file:
                text = file.read()
        else:
            text, offset, etag = "", None, None
            while True:
                page = self._tools().knowledge_fetch(locator=program, **(
                    {} if offset is None else {"body_offset": offset, "etag": etag}))
                text += page.get("body") or ""
                offset, etag = page.get("next"), page.get("etag")
                if offset is None:
                    break
        section = re.search(r"^## Banned[ \t]*\n(.*?)(?=^## |\Z)", text, re.S | re.M)
        banned = [line.strip().lstrip("-* ").strip() for line in section.group(1).splitlines()
                  if line.strip()] if section else []
        return text, "sha256:" + hashlib.sha256(text.encode()).hexdigest(), banned

    def _worker(self, propose, state, last, seconds):
        """A worker seat proposes by reporting its task. The task's brief is its
        program; the verdict on its last proposal reaches it as a rejection."""
        tools_, task, started, pause = self._tools(), propose["task"], time.monotonic(), 1
        def read():
            item = tools_.task_status(task_path=task)
            meta = (item.get("item") or item)["metadata"]
            return meta["status"], meta.get("report") or {}
        status, report = read()
        if status == "open" and propose.get("seat"):
            tools_.task_delegate(task_path=task, seat_id=propose["seat"])
        elif status == "reported" and last and report.get("op_id") == last.get("report"):
            tools_.task_reject(task_path=task, reason=(
                f"Loop iteration {last['iteration']}: {last['verdict']} ({last['reason']}), metric {last['metric']}; "
                f"the incumbent is {state['best']['metric']} and {state['direction']} is better. "
                f"{last.get('error') or ''}\nMake one different change inside {', '.join(state['surface'])}, "
                "leave it uncommitted in the worktree, and report this task again.").strip())
        while True:
            status, report = read()
            fresh = status == "reported" and not (last and report.get("op_id") == last.get("report"))
            spent = round(time.monotonic() - started, 3)
            if fresh:
                return report.get("summary") or "", None, spent, report.get("op_id")
            if status in ("accepted", "done", "closed"):
                return "", f"task is {status}: nobody will propose", spent, None
            if seconds and spent >= seconds:
                return "", "timeout", spent, None
            time.sleep(pause)
            pause = min(pause * 2, 60)

    def _propose(self, cwd, propose, state, seconds):
        """(description, failure, seconds)."""
        started = time.monotonic()
        if callable(propose):
            try:
                said, failure = propose(Object(_objects(state))), None
            except Exception as error:
                said, failure = "", f"{type(error).__name__}: {error}"
            spent = round(time.monotonic() - started, 3)
        else:
            prompt = "\n\n".join(part for part in [
                state["program"],
                "## Banned\n" + "\n".join(f"- {item}" for item in state["banned"]) if state["banned"] else "",
                "## Last attempts\n" + "\n".join(json.dumps(row, ensure_ascii=False) for row in state["ledger_tail"]),
                f"## This iteration\nIteration {state['iteration']}; the incumbent metric is {state['best']['metric']} "
                f"({state['direction']} is better). Make one change, only inside: {', '.join(state['surface'])}. "
                "Print a one-line description of the change as the last line.",
            ] if part)
            done, spent = self._command(cwd, propose, seconds, prompt)
            said = (done.out.strip().splitlines() or [""])[-1]
            failure = "timeout" if done.timed_out else None if done.code == 0 else \
                f"exit {done.code}: {done.err[-400:]}".strip()
        return " ".join(str(said or "").split())[:200], failure, spent

    def _append(self, cwd, rows, subject, trailer):
        os.makedirs(os.path.join(cwd, ".loop"), exist_ok=True)
        with open(os.path.join(cwd, self.LEDGER), "a", encoding="utf-8") as file:
            for row in rows:
                file.write(json.dumps(row, ensure_ascii=False) + "\n")
        self._git(cwd, "add", "-f", "--", self.LEDGER)
        self._git(cwd, "commit", "-q", "-m", f"{subject}\n\n{trailer}", "--", self.LEDGER)

    def _discard(self, cwd):
        self._git(cwd, "reset", "-q", "--hard")
        self._git(cwd, "clean", "-qfd")

    def run(self, cwd, **plan):
        """Iterate until the budget or a stop rule ends it. Returns
        `{status, stop_reason, best: {metric, commit, iteration}, iterations,
        kept, discarded, seconds, experiments_per_hour, ledger}`."""
        return self._drive(cwd, None, **plan)

    def step(self, cwd, **plan):
        """Exactly one iteration, or the settlement of an interrupted one: the
        unit a `cron` wake runs for a slow oracle. Same arguments as `run`."""
        return self._drive(cwd, 1, **plan)

    def _drive(self, cwd, limit, *, surface=None, oracle=None, locked=None, propose=None, budget=None,
               direction="min", program=None, fast_fail=None, task=None):
        cwd = os.path.realpath(cwd)
        surface, locked = self._paths("surface", surface), self._paths("locked", locked)
        clash = [path for path in surface if self._within(path, locked)] + \
            [path for path in locked if self._within(path, surface)]
        if clash:
            raise ValueError(f"loop surface and locked overlap at {clash[0]!r}: the scorer cannot be editable")
        if not isinstance(oracle, (list, tuple)) or not oracle:
            raise ValueError("loop needs oracle=[argv]: a command whose last stdout line is JSON {\"metric\": number}")
        if direction not in ("min", "max"):
            raise ValueError("loop direction is 'min' or 'max'")
        if not callable(propose) and not (isinstance(propose, dict) and propose.get("task")) \
                and (not isinstance(propose, (list, tuple)) or not propose):
            raise ValueError("loop needs propose=: a callable propose(state) -> description, an argv list, "
                             "or {'task': path, 'seat': id} for a worker seat")
        budget = dict(budget or {})
        if set(budget) - set(self.BUDGET) or not (budget.get("iterations") or budget.get("seconds")):
            raise ValueError("loop needs a budget: pass budget={'iterations': N} or {'seconds': N}; "
                             f"other keys: {', '.join(self.BUDGET[2:])}")
        try:
            top = os.path.realpath(self._git(cwd, "rev-parse", "--show-toplevel").strip())
            home = os.path.realpath(self._git(cwd, "rev-parse", "--absolute-git-dir").strip())
            common = os.path.realpath(os.path.join(cwd, self._git(cwd, "rev-parse", "--git-common-dir").strip()))
        except (RuntimeError, OSError):
            top = home = common = None
        if top != cwd or home == common:
            raise ValueError(f"loop_not_a_worktree: {cwd} is not the root of a linked Git worktree. Pass one the loop "
                             "may reset: workspace_prepare gives one, or `git worktree add <path> -b <branch>`")
        missing = [path for path in locked if not os.path.exists(os.path.join(cwd, path))]
        if missing:
            raise ValueError(f"loop locked path {missing[0]!r} does not exist in {cwd}")
        lock = open(os.path.join(home, "loop.lock"), "a+")
        try:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError:
                lock.seek(0)
                return Data({"status": "already_running", "stop_reason": "already_running",
                             "holder": lock.read().strip()})
            lock.truncate(0)
            lock.write(_execution)
            lock.flush()
            return self._locked(cwd, home, limit, surface, oracle, locked, propose, budget, direction, program,
                                fast_fail, f"Task: {task}" if task else f"Asked: operator {time.strftime('%Y-%m-%d')}")
        finally:
            lock.close()

    def _locked(self, cwd, home, limit, surface, oracle, locked, propose, budget, direction, program, fast_fail,
                trailer):
        now = lambda: time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        marker = os.path.join(home, "loop.open")
        header, rows = self._rows(cwd)
        done = 0
        if os.path.exists(marker) and header is not None:
            # An iteration was cut short: drop its candidate and record it once.
            with open(marker) as file:
                opened = int(file.read().strip() or 0)
            if opened > rows[-1]["iteration"]:
                if re.match(rf"loop keep {opened}:", self._git(cwd, "log", "-1", "--format=%s")):
                    self._git(cwd, "reset", "-q", "--hard", "HEAD~1")
                self._discard(cwd)
                row = {"iteration": opened, "at": now(), "execution": _execution, "program": None,
                       "description": "", "verdict": "discard", "reason": "interrupted", "metric": None,
                       "best_before": None, "changed": [], "oracle_seconds": 0, "propose_seconds": 0,
                       "commit": None, "locked": header["locked"]}
                self._append(cwd, [row], f"loop {opened}: discard interrupted", trailer)
                rows.append(row)
                done = 1
            os.remove(marker)
        dirty = self._changed(cwd)
        if dirty:
            raise ValueError(f"loop_dirty: {cwd} has uncommitted changes ({', '.join(dirty[:3])}); "
                             "commit or discard them first: the loop resets this worktree")
        identity = self._identity(cwd, locked)
        if header is None:
            reason, metric, extra, spent, error = self._score(cwd, oracle, budget.get("oracle_seconds"))
            self._discard(cwd)
            if reason:
                raise ValueError(f"loop_no_baseline: the oracle did not score the untouched tree ({reason}) {error}".strip())
            header = {"loop": 1, "at": now(), "locked": identity, "direction": direction,
                      "surface": surface, "oracle": [str(part) for part in oracle]}
            rows = [{"iteration": 0, "at": now(), "execution": _execution, "program": None,
                     "description": "baseline", "verdict": "keep", "reason": "baseline", "metric": metric,
                     "best_before": None, "changed": [], "oracle_seconds": spent, "propose_seconds": 0,
                     "commit": self._git(cwd, "rev-parse", "HEAD").strip(), "locked": identity,
                     **({"oracle": extra} if extra else {})}]
            self._append(cwd, [header, rows[0]], "loop 0: baseline", trailer)
        stop = None
        if header["locked"] != identity:
            stop = "oracle_changed_between_runs"
        elif header["direction"] != direction:
            raise ValueError(f"loop direction is {header['direction']!r} in this ledger; a new direction is a new loop")
        while stop is None:
            text, pinned, banned = self._program(cwd, program)
            best = [row for row in rows if row["verdict"] == "keep"][-1]
            tried = [row for row in rows if row["iteration"] > 0]
            flat = 0
            for row in reversed(tried):
                if row["verdict"] == "keep" or row["program"] != pinned and row["reason"] != "interrupted":
                    break
                flat += 1
            if budget.get("iterations") and len(tried) >= budget["iterations"]:
                stop = "iterations"
            elif budget.get("seconds") and sum(r["oracle_seconds"] + r["propose_seconds"] for r in rows) >= budget["seconds"]:
                stop = "seconds"
            elif budget.get("plateau") and flat >= budget["plateau"]:
                stop = "plateau"
            elif budget.get("usage") and not (limit is not None and done >= limit):
                # An observation, not a reservation: only refuse to start another iteration.
                used = [account.get("used") for account in (self._tools().usage_read().get("providers") or {}).values()]
                if any(share is not None and share >= budget["usage"] for share in used):
                    stop = "usage"
            if stop or (limit is not None and done >= limit):
                break
            number = rows[-1]["iteration"] + 1
            with open(marker, "w") as file:
                file.write(str(number))
            row = {"iteration": number, "at": now(), "execution": _execution, "program": pinned,
                   "description": "", "verdict": "discard", "reason": None, "metric": None,
                   "best_before": best["metric"], "changed": [], "oracle_seconds": 0, "propose_seconds": 0,
                   "commit": None, "locked": identity}
            state = {"iteration": number, "best": {key: best[key] for key in ("metric", "commit", "iteration")},
                     "program": text, "banned": banned, "ledger_tail": rows[-5:], "surface": surface,
                     "direction": direction, "cwd": cwd}
            if isinstance(propose, dict):
                said, failure, row["propose_seconds"], row["report"] = self._worker(
                    propose, state, next((r for r in reversed(rows) if r.get("report")), None),
                    budget.get("propose_seconds"))
                row["description"] = " ".join(said.split())[:200]
            else:
                row["description"], failure, row["propose_seconds"] = self._propose(
                    cwd, propose, state, budget.get("propose_seconds"))
            changed = row["changed"] = self._changed(cwd)
            if failure:
                row["reason"], row["error"] = "proposer_failed", failure
            elif self._identity(cwd, locked) != identity:
                row["reason"] = "oracle_changed"
            elif not changed:
                row["reason"] = "no_change"
            elif not all(self._within(path, surface) for path in changed):
                row["reason"] = "out_of_surface"
            else:
                if fast_fail:
                    check, spent = self._command(cwd, fast_fail, budget.get("oracle_seconds"))
                    row["oracle_seconds"] = spent
                    if check.code != 0:
                        row["reason"], row["error"] = "fast_fail", check.err[-400:]
                if row["reason"] is None:
                    reason, metric, extra, spent, error = self._score(cwd, oracle, budget.get("oracle_seconds"))
                    row["oracle_seconds"] = round(row["oracle_seconds"] + spent, 3)
                    row["metric"] = metric
                    if extra:
                        row["oracle"] = extra
                    if error:
                        row["error"] = error
                    gain = None if reason else (best["metric"] - metric if direction == "min" else metric - best["metric"])
                    row["reason"] = reason or ("better" if gain > (budget.get("min_delta") or 0) else "not_better")
            if row["reason"] == "better":
                # Stage what the proposer changed, which the check above held to the surface.
                self._git(cwd, "add", "-f", "--", *changed)
                self._git(cwd, "commit", "-q", "-m",
                          f"loop keep {number}: {row['description'] or 'candidate'}\n\nmetric {row['metric']}\n\n{trailer}")
                row["verdict"], row["commit"] = "keep", self._git(cwd, "rev-parse", "HEAD").strip()
            self._discard(cwd)
            self._append(cwd, [row], f"loop {number}: {row['verdict']} {row['reason']}", trailer)
            os.remove(marker)
            rows.append(row)
            done += 1
            if self._identity(cwd, locked) != identity:
                # An ignored scorer file changed: a reset cannot bring it back.
                stop = "oracle_not_restored"
        best = [row for row in rows if row["verdict"] == "keep"][-1]
        tried = [row for row in rows if row["iteration"] > 0]
        seconds = round(sum(row["oracle_seconds"] + row["propose_seconds"] for row in rows), 3)
        last = rows[-1]
        return Data(_objects({
            "status": "stopped" if stop else "running", "stop_reason": stop,
            "best": {key: best[key] for key in ("metric", "commit", "iteration")},
            "iterations": len(tried), "kept": sum(row["verdict"] == "keep" for row in tried),
            "discarded": sum(row["verdict"] == "discard" for row in tried), "seconds": seconds,
            "experiments_per_hour": round(len(tried) * 3600 / seconds, 1) if seconds else None,
            "last": {key: last[key] for key in ("iteration", "verdict", "reason", "metric", "description")},
            "ledger": self.LEDGER,
        }))


class Servitor:
    """Build anything interactive or remote as a servitor: one WASM file with one named job.

        path = servitor.new("clock", kit="game")     # game, screen, sim, cad, worker
        built = servitor.build(path)                 # compile, store; {id, revision, play, wasm, bytes}
        print(built.play)                            # [Play clock](artifact:ID:REVISION)
        built = servitor.build(path, update=built)   # the same artifact, next revision

    `servitor.orient()` is the guide. A failed build raises and stores nothing, so the
    last working revision stays playable.
    """
    TARGET = "wasm32-unknown-unknown"

    def __init__(self, server=None):
        self._server = server

    def _tools(self, server):
        return server or self._server or bboxy

    def orient(self, server=None):
        """The guide: what a servitor is, what it is written against, where it runs."""
        return Text(self._tools(server).servitor_orient()["guide"])

    def new(self, name, kit="game", path=None, server=None):
        """Write a new servitor crate from a kit and return its directory. Never overwrites."""
        made = self._tools(server).servitor_new(name=name, kit=kit)
        root = os.fspath(path) if path else name
        files = {}
        for entry in made["files"]:
            prefix, *parts = entry["path"].split("/")
            if prefix != name or not parts or any(p in ("", ".", "..") for p in parts):
                raise ValueError("invalid servitor template path")
            target = os.path.join(root, *parts)
            if target in files:
                raise ValueError("duplicate servitor template path")
            files[target] = entry["text"]
        os.mkdir(root)  # FileExistsError when anything is already there
        for target, text in files.items():
            os.makedirs(os.path.dirname(target), exist_ok=True)
            with open(target, "x", encoding="utf-8") as out:
                out.write(text)
        return root

    def build(self, path, update=None, server=None):
        """Compile the crate at `path` and store its cartridge. `update` is an earlier
        result (or {id, revision}): the same artifact moves to its next revision."""
        path = os.fspath(path)
        manifest = open(os.path.join(path, "Cargo.toml"), encoding="utf-8").read()
        found = re.search(r'^name\s*=\s*"([^"]+)"', manifest, re.M)
        if not found:
            raise ValueError(f"{path}/Cargo.toml has no package name")
        name = found.group(1)
        built = sh(f"cargo build --lib --release --target {self.TARGET} --target-dir target "
                   "--message-format=json-render-diagnostics", cwd=path)
        if not built.ok:
            hint = (f"\nthe {self.TARGET} target is missing: rustup target add {self.TARGET}"
                    if "target may not be installed" in built.err or "can't find crate for `core`" in built.err else "")
            raise RuntimeError(f"servitor build failed; nothing was stored\n{built.err.rstrip()}{hint}")
        # A previous .wasm can survive a manifest change. Only use this build's output.
        manifest_path = os.path.realpath(os.path.join(path, "Cargo.toml"))
        outputs = []
        for line in built.out.splitlines():
            event = json.loads(line)
            if (event.get("reason") == "compiler-artifact"
                    and os.path.realpath(event["manifest_path"]) == manifest_path
                    and "cdylib" in event["target"]["crate_types"]):
                outputs.extend(file for file in event["filenames"] if file.endswith(".wasm"))
        if len(outputs) != 1 or not os.path.isfile(outputs[0]):
            raise RuntimeError("expected one cdylib WASM output; nothing was stored")
        wasm = outputs[0]
        tools_ = self._tools(server)
        if update is None:
            saved = tools_.artifact_store(media_type="application/wasm", source_path=wasm)
        else:
            saved = tools_.artifact_update(id=update["id"], expected_revision=update["revision"], source_path=wasm)
        return Data(_objects({
            "id": saved["id"], "revision": saved["revision"], "name": name, "wasm": wasm,
            "bytes": os.path.getsize(wasm),
            "play": f"[Play {name}](artifact:{saved['id']}:{saved['revision']})",
            "follow": f"[Play {name}](artifact:{saved['id']})",
            "say": "Put the play link on its own line; say its job, how to watch it and how to dismiss it.",
        }))


class Plugin:
    """One plugin as an object. Its methods are the functions it registered.

        plugins.gitkb.create_next(family="tasks", title="Fix wakes")
        plugins.logs.sql("select kind, count(*) from events where at > ?", since)

    `dir(plugin)` names the methods and `help(plugin.method)` gives a signature.
    `sql` is a convention, not a host feature: a plugin has it when it has
    something to query. The text reaches the plugin unchanged and what it means
    is the plugin's own business; rows come back as objects.
    """
    def __init__(self, entry, server):
        self._name, self._server = entry["name"], server
        self._methods = {method["name"]: method for method in entry.get("methods") or []}

    def __repr__(self):
        return f"<plugin {self._name}: {', '.join(sorted(self._methods)) or 'no methods'}>"

    def __dir__(self):
        return sorted(self._methods)

    def __getattr__(self, name):
        if name.startswith("_"):
            raise AttributeError(name)
        if name not in self._methods:
            raise AttributeError(f"plugin {self._name} has no method {name!r}; "
                                 f"it has: {', '.join(sorted(self._methods)) or 'none'}")
        method = self._methods[name]

        def function(*arguments, _op_id=None, _timeout_ms=None, **fields):
            if name == "sql" and arguments and isinstance(arguments[0], str):
                fields = {"query": arguments[0], **({"params": list(arguments[1:])} if arguments[1:] else {}),
                          **fields}
            elif len(arguments) == 1 and isinstance(arguments[0], dict) and not fields:
                fields = arguments[0]
            elif arguments:
                raise TypeError(f"{self._name}.{name} takes keywords or one dict of arguments")
            data = mcp._call_sync(self._server, "plugin_call",
                                  {"plugin": self._name, "method": name, "arguments": fields},
                                  _op_id, _timeout_ms).data
            result = data.get("result") if isinstance(data, dict) and "result" in data else data
            if name == "sql":
                rows = result.get("rows") if isinstance(result, dict) and "rows" in result else result
                return Rows(_objects(rows if isinstance(rows, list) else [rows]))
            return _ready(result)
        function.__name__ = function.__qualname__ = name
        function.__doc__ = (_signature({"name": name, "inputSchema": method.get("inputSchema")})
                            + "\n\n" + method.get("description", ""))
        return function


class Plugins:
    """Every enabled plugin of this seat as an object: `plugins.<name>.<method>(...)`.

    `dir(plugins)` names them. A name with a dash is also `plugins["my-name"]`.
    Plugins add nothing to the MCP tool catalogue; this is where they live.
    """
    def __init__(self, server="bboxy"):
        self._server, self._found = server, None

    def _all(self):
        """The plugins `orient` lists for this seat, read once per run."""
        if self._found is None:
            data = mcp._call_sync(self._server, "orient", {}).data
            listed = data.get("plugins") if isinstance(data, dict) else None
            self._found = {entry["name"]: Plugin(entry, self._server) for entry in listed or []}
        return self._found

    def __repr__(self):
        return f"<plugins: {', '.join(sorted(self._all())) or 'none enabled'}>"

    def __dir__(self):
        return sorted(name.replace("-", "_") for name in self._all())

    def __iter__(self):
        return iter(sorted(self._all()))

    def __getitem__(self, name):
        found = self._all()
        if name not in found:
            raise KeyError(f"no enabled plugin {name!r}; enabled: {', '.join(sorted(found)) or 'none'}")
        return found[name]

    def __getattr__(self, name):
        if name.startswith("_"):
            raise AttributeError(name)
        for known, plugin in self._all().items():
            if name in (known, known.replace("-", "_")):
                return plugin
        raise AttributeError(f"no enabled plugin {name!r}; enabled: {', '.join(sorted(self._all())) or 'none'}")


mcp = MCP()
tools = mcp
plugins = Plugins()
# The host's own tools are plain functions: `await bboxy.orient()`.
bboxy = Server("bboxy")
commands = Commands()
fs = Files()
host = Hosts()
local = host("local")
store = Store(os.path.expanduser(_launch["state"]))
den = Den()
sql = Sql(os.path.dirname(os.path.dirname(os.path.dirname(_launch["state"]))), _launch["context"],
          os.path.basename(os.path.dirname(os.path.dirname(_launch["state"]))))
attention = Attention()
watch = Watches()
focus = Focus()
swarm = Swarm()
ios = Ios()
desktop = Desktop()
loop = Loop()
servitor = Servitor()
inputs = _objects(_launch.get("inputs", {}))
execution = _objects({**_launch["context"], "execution_id": _execution})
workspace = execution.get("workspace")
# Regular imports from the actual source checkout work just as local scripts do.
sys.path.insert(0, os.getcwd())
shared = Shared(os.path.expanduser(_launch["shared"]),
                {"seat": _launch["context"].get("seat_id"),
                 "session": os.path.basename(os.path.dirname(os.path.dirname(_launch["state"])))})
shared._load(globals())

_NAME = "<python_execute>"


async def _main():
    source = _launch["source"]
    linecache.cache[_NAME] = (len(source), None, source.splitlines(True), _NAME)
    tree = ast.parse(source, _NAME, "exec")
    # A final bare expression is the run's result, as in a notebook cell.
    last = tree.body[-1] if tree.body else None
    if isinstance(last, ast.Expr):
        tree.body[-1] = ast.copy_location(
            ast.Assign(targets=[ast.Name(id="_", ctx=ast.Store())], value=last.value), last)
        ast.fix_missing_locations(tree)
    globals().pop("_", None)
    result = eval(compile(tree, _NAME, "exec", flags=ast.PyCF_ALLOW_TOP_LEVEL_AWAIT), globals(), globals())
    if inspect.isawaitable(result):
        await result
    final = globals().get("_")
    if isinstance(last, ast.Expr) and final is not None and not isinstance(final, _Displayed):
        emit(final)


REMIND_EVERY = 120


def _remind(now=None, force=False):
    """The run's result carries this seat's `focus` and `attention` as two short
    fields when the seat has not heard them yet. The seat decides
    (`attention_get {result: true}`, term mcp/attention.rs `gate`): it says them
    when they changed, when something due has waited past its cooldown, and at
    least every half hour; otherwise `brief` is null and the result stays clean.
    Wakes are gated by the same rule but remembered apart: a background run's
    result lands just before its completion wake and must not silence it.
    Without a seat that answers, at most every REMIND_EVERY seconds (always when
    `force`); the marker is a file in the session store."""
    now = time.time() if now is None else now
    try:
        # Quiet: the lookup keeps its receipt but is not one of the run's steps.
        response = _rpc_sync("call", {"server": "bboxy", "tool": "attention_get", "arguments": {"result": True},
                                      "op_id": None, "timeout_ms": 5000, "quiet": True})
        result = response["result"]
        seen = None if result.get("isError") else MCPResult(result, response["request_op_id"]).data
        seen = seen if isinstance(seen, dict) else None
    except BaseException:
        seen = None
    reminder = (seen or {}).get("reminder")
    gated = isinstance(reminder, dict) and "brief" in reminder
    if gated and reminder["brief"] is None and not force:
        return None
    marker = os.path.join(store._directory, ".reminded")
    if not gated:
        try:
            if not force and now - os.stat(marker).st_mtime < REMIND_EVERY:
                return None
        except FileNotFoundError:
            pass
    fields = {}
    goal = focus.get()
    if goal:
        fields["focus"] = goal
    if isinstance(seen, dict):
        summary = {}
        tasks = [t.get("title") or t.get("path") for t in seen.get("tasks") or [] if isinstance(t, dict)]
        if tasks:
            summary["tasks"] = [str(t)[:120] for t in tasks[:5]]
        # What is due, as the seat's attention_get words it (term mcp/attention.rs):
        # first in the summary, so a result that names tasks also says what to do.
        due = (reminder or {}).get("due") or []
        due = [f'{d.get("title") or d.get("path")}: {d.get("next")}'[:240]
               for d in due if isinstance(d, dict)][:3]
        if due:
            summary = {"due": due, **summary}
        if seen.get("tasks_error"):
            # The seat's tasks could not be read; never shown as "no tasks".
            summary["tasks_error"] = str(seen["tasks_error"])[:120]
        rules = len((seen.get("policy") or {}).get("rules") or [])
        if rules:
            summary["rules"] = rules
        if seen.get("muted"):
            summary["muted"] = True
        if summary:
            fields["attention"] = summary
    if not fields:
        return None
    os.makedirs(store._directory, mode=0o700, exist_ok=True)
    with open(marker, "a"):
        pass
    os.utime(marker, (now, now))
    _rpc_sync("reminder", fields)
    return fields


def _report(error):
    """The traceback from the script's own first frame down, not the worker's."""
    trace = error.__traceback__
    while trace is not None and trace.tb_frame.f_code.co_filename != _NAME:
        trace = trace.tb_next
    traceback.print_exception(type(error), error, trace or error.__traceback__)


try:
    try:
        asyncio.run(_main())
    finally:
        try:
            _remind()
        except BaseException:
            pass
except SystemExit as stop:
    # sys.exit() or sys.exit(0) ends a script that is done.
    sys.exit(stop.code)
except ToolError as error:
    # A private callback preserves structure without parsing user stderr.
    # The receipt is observational; never retry the original nested operation.
    try:
        _rpc_sync("failure", {"failure": {
            "error": {"code": error.code, "message": error.message,
                      "op_id": error.request_op_id, "server": error.server,
                      "tool": error.tool, "unknown": error.unknown},
            "request_op_id": error.request_op_id, "server": error.server,
            "tool": error.tool, "hints": error.hints,
        }})
    except BaseException:
        pass
    _report(error)
    sys.exit(1)
except BaseException as error:
    _report(error)
    sys.exit(1)
