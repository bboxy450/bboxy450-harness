# Copyright 2026 Boxy (bboxy450) and contributors.
# SPDX-License-Identifier: LicenseRef-Respectful-Slop-1.0-Draft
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
import shutil
import socket
import sys
import tempfile
import time
import urllib.parse
import traceback

_launch = json.loads(sys.stdin.readline())
_address = _launch["socket"]
_execution = _launch["execution_id"]
_secret = _launch["callback_token"]
_max_frame = 8 * 1024 * 1024
_UNSET = object()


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


def _rpc_sync(method, arguments):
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
        if self.get("stdout_truncated"):
            raise ValueError("command stdout exceeded the retained budget; stdout_resource contains only the retained prefix. Narrow the read or explicitly write an output file; do not replay mutating scripts")
        return json.loads(self.stdout_bytes)


class Commands:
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
        }))
        if check and result["exit_code"] != 0:
            raise ToolError({"error": {"code": "command_failed"}, "command": result})
        return result

    async def shell(self, source, **kwargs):
        return await self.run(["/bin/sh", "-c", source], **kwargs)

    async def available(self, name):
        return await _rpc("available", {"name": name})

    def __getattr__(self, name):
        if name.startswith("_"):
            raise AttributeError(name)
        async def command(*args, **kwargs):
            return await self.run([name, *args], **kwargs)
        return command


class Shell(Object, _Ready):
    """What `sh` returns: `.out`, `.err`, `.code`, `.ok`, `.json()`."""
    @property
    def out(self):
        return base64.b64decode(self["stdout_base64"]).decode(errors="replace")

    @property
    def err(self):
        return base64.b64decode(self["stderr_base64"]).decode(errors="replace")

    @property
    def code(self):
        return self["exit_code"]

    @property
    def ok(self):
        return self["exit_code"] == 0

    def json(self):
        return json.loads(self.out)

    def __str__(self):
        return self.out


def sh(command, *, check=False, input=None, cwd=None, timeout_ms=None):
    """Run a shell command and return its result at once.

        status = sh("git status --porcelain").out
        sh("cargo fmt --check", check=True)      # raises with stderr on a non-zero exit
    """
    if not isinstance(command, str):
        raise TypeError("sh takes one command string; for an argv list use commands.run([...])")
    encoded = None if input is None else base64.b64encode(
        input if isinstance(input, bytes) else str(input).encode()).decode()
    result = Shell(_rpc_sync("command", {
        "argv": ["/bin/sh", "-c", command], "cwd": os.fspath(cwd) if cwd else None,
        "input_base64": encoded, "timeout_ms": timeout_ms,
    }))
    if check and not result.ok:
        raise RuntimeError(f"`{command}` exited {result.code}\n{result.err or result.out}".rstrip())
    return result


class Files:
    """Small file helpers for the edits scripts do most."""
    def read(self, path):
        """A text file's contents."""
        return Text(open(path, encoding="utf-8", errors="replace").read())

    def write(self, path, text):
        """Write a text file whole; returns the characters written."""
        with open(path, "w", encoding="utf-8") as output:
            return output.write(text)

    def lines(self, path, start=1, end=None):
        """Numbered lines `start..end` of a text file, as one string."""
        rows = open(path, encoding="utf-8", errors="replace").read().splitlines()
        end = len(rows) if end is None else min(end, len(rows))
        return Text("".join(f"{number}\t{rows[number - 1]}\n" for number in range(max(start, 1), end + 1)))

    def replace(self, path, old, new, *, count=1):
        """Replace `old` with `new` in a file, exactly `count` times (None: every one).

        Raises without writing when `old` occurs a different number of times, and
        says how many it found and where the closest line is.
        """
        text = open(path, encoding="utf-8").read()
        found = text.count(old)
        if found == 0 or (count is not None and found != count):
            first = old.strip().splitlines()[0] if old.strip() else ""
            near = [f"{number}: {line.strip()}" for number, line in enumerate(text.splitlines(), 1)
                    if first and (first[:24] in line or line.strip()[:24] in first) and line.strip()][:3]
            raise ValueError(f"{path}: expected {count if count is not None else 'at least 1'} occurrence(s) "
                             f"of the old text, found {found}; nothing was written"
                             + ("; closest lines: " + " | ".join(near) if near and not found else ""))
        with open(path, "w", encoding="utf-8") as output:
            output.write(text.replace(old, new) if count is None else text.replace(old, new, count))
        done = found if count is None else count
        # The card shows the edit as a diff's line counts; the text stays here.
        _rpc_sync("edited", {"path": os.fspath(path), "line": text[:text.index(old)].count("\n") + 1,
                             "removed": done * len(old.splitlines()), "added": done * len(new.splitlines())})
        return done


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

    def path(self, key):
        """The file that holds `key`, to hand to a command."""
        if not isinstance(key, str) or not 1 <= len(key) <= 128 or any(c.isprintable() is False and c != " " for c in key):
            raise ValueError(f"store key must be a string of 1 to 128 characters, got {key!r}")
        # A plain key keeps its old file name; anything else is percent-encoded.
        name = key if self._KEY.fullmatch(key) else urllib.parse.quote(key, safe="")
        return os.path.join(self._directory, name + ".json")

    def __setitem__(self, key, value):
        path = self.path(key)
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
        _rpc_sync("stored", {"key": key, "bytes": len(data)})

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
        try:
            os.remove(self.path(key))
        except FileNotFoundError:
            raise KeyError(key) from None
        _rpc_sync("stored", {"key": key, "bytes": None})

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
                os.remove(self.path(key))
            except FileNotFoundError:
                pass
        _rpc_sync("stored", {"key": None})

    def __repr__(self):
        return f"<store {self.keys()}>"


class Den:
    """The formal loop as functions over the `bboxy450-den` checker. Each returns
    data and prints nothing; a verdict (unsound, does not conform) is a value,
    while a missing checker or a crash raises RuntimeError with its stderr.

        report = den.check("specs/outbox.den")
        report.sound or [(d.line, d.code, d.repair) for d in report.diagnostics]
    """
    def _run(self, *arguments):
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
        return result.ok, [line for line in result.out.splitlines() if line]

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
            tasks = self._pages(t.task_list, include_unassigned=True)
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


mcp = MCP()
tools = mcp
# The host's own tools are plain functions: `await bboxy.orient()`.
bboxy = Server("bboxy")
commands = Commands()
fs = Files()
store = Store(_launch["state"])
den = Den()
swarm = Swarm()
inputs = _objects(_launch.get("inputs", {}))
execution = _objects({**_launch["context"], "execution_id": _execution})
workspace = execution.get("workspace")
# Regular imports from the actual source checkout work just as local scripts do.
sys.path.insert(0, os.getcwd())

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


def _report(error):
    """The traceback from the script's own first frame down, not the worker's."""
    trace = error.__traceback__
    while trace is not None and trace.tb_frame.f_code.co_filename != _NAME:
        trace = trace.tb_next
    traceback.print_exception(type(error), error, trace or error.__traceback__)


try:
    asyncio.run(_main())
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
