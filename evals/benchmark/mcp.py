"""Bounded, synchronous stdio client for the benchmark's pinned mmcg server."""

from __future__ import annotations

from pathlib import Path
from copy import deepcopy
import os
import re
import selectors
import subprocess
import time

from .artifacts import BenchmarkError, canonical, parse_json


CATALOG_KEY = "io.github.xcrft/mmcg-catalog"
CATALOG_VERSION = 1


def _catalog_names(names):
    return (isinstance(names, list)
            and all(isinstance(name, str) and re.fullmatch(r"[a-zA-Z0-9._-]{1,128}", name) for name in names)
            and len(set(names)) == len(names))


def _catalog_version(extension):
    version = extension.get("version") if isinstance(extension, dict) else None
    if type(version) is not int or version < 1:
        raise BenchmarkError("mcp_protocol", "invalid native catalog version")
    return version


def _catalog_result(result, names, selective):
    tools = result.get("tools")
    if "nextCursor" in result or not isinstance(tools, list) or not all(isinstance(t, dict) for t in tools):
        raise BenchmarkError("mcp_protocol", "invalid or partial native catalog")
    listed = [tool.get("name") for tool in tools]
    if not _catalog_names(listed):
        raise BenchmarkError("mcp_protocol", "invalid native tool names")
    if selective:
        meta = result.get("_meta")
        extension = meta.get(CATALOG_KEY) if isinstance(meta, dict) else None
        if (_catalog_version(extension) != CATALOG_VERSION or set(extension) != {"version", "names"}
                or set(result) != {"tools", "_meta"} or listed != names
                or not _catalog_names(extension["names"]) or not extension["names"]):
            raise BenchmarkError("mcp_protocol", "invalid selective catalog response")
        inventory = set(extension["names"])
    else:
        inventory = set(listed)
    if not set(names) <= inventory:
        raise BenchmarkError("mcp_protocol", "native catalog lacks requested tools")
    by_name = {tool["name"]: tool for tool in tools}
    selected = {name: by_name[name] for name in names}
    for tool in selected.values():
        schema = tool.get("inputSchema")
        if (not isinstance(schema, dict) or schema.get("type") != "object"
                or not isinstance(schema.get("properties"), dict)):
            raise BenchmarkError("mcp_protocol", "invalid native tool schema")
    return inventory, selected


def result_body(result):
    """Require agreement between structured and text MCP representations."""
    if not isinstance(result, dict):
        raise ValueError("missing result")
    bodies = [result[key] for key in ("structured_content", "structuredContent") if result.get(key) is not None]
    texts = [part["text"] for part in result.get("content", [])
             if isinstance(part, dict) and part.get("type") == "text" and isinstance(part.get("text"), str)]
    if len(texts) == 1:
        bodies.append(parse_json(texts[0].encode()))
    if not bodies or not isinstance(bodies[0], dict) or any(body != bodies[0] for body in bodies[1:]):
        raise ValueError("inconsistent tool result")
    return bodies[0]


class McpClient:
    """One sequential connection, with no sampling, roots or elicitation access.

    The server inherits the outer trial's process group. The caller must be
    supervised by benchmark.run_trial or an equivalent group-owning harness.
    """

    def __init__(self, command: list[str], *, cwd: Path, env: dict[str, str],
                 timeout: float = 10, output_limit: int = 128 * 1024,
                 request_limit: int = 16 * 1024):
        if type(request_limit) is not int or not 1 <= request_limit <= 4 * 1024 * 1024:
            raise BenchmarkError("invalid_limits", "MCP request_limit must be an integer from 1 to 4194304 bytes")
        self.timeout, self.output_limit = timeout, output_limit
        self._request_limit = request_limit
        self.next_id = 0
        self.pending = bytearray()
        self.selector = selectors.DefaultSelector()
        self.process = None
        try:
            self.process = subprocess.Popen(command, cwd=cwd, env=env, stdin=subprocess.PIPE,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, close_fds=True)
            for stream, label in ((self.process.stdout, "stdout"), (self.process.stderr, "stderr")):
                os.set_blocking(stream.fileno(), False)
                self.selector.register(stream, selectors.EVENT_READ, label)
            os.set_blocking(self.process.stdin.fileno(), False)
            response = self.request("initialize", {
                "protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "mastermind-benchmark", "version": "1"},
            })
            if response.get("protocolVersion") not in {"2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"}:
                raise BenchmarkError("mcp_protocol", "unsupported MCP protocol version")
            self._initialize_result = deepcopy(response)
            self._write({"jsonrpc": "2.0", "method": "notifications/initialized"},
                        time.monotonic() + timeout)
        except (OSError, ValueError) as error:
            self.close()
            raise BenchmarkError("mcp_unavailable", "cannot start the pinned MCP server") from error
        except BaseException:
            self.close()
            raise

    @property
    def initialize_result(self) -> dict:
        """Return the accepted negotiation reply without exposing mutable state."""
        return deepcopy(self._initialize_result)

    def _write(self, value: dict, deadline: float) -> None:
        body = canonical(value) + b"\n"
        if len(body) > self._request_limit:
            raise BenchmarkError("mcp_request_limit", "MCP request exceeds its byte cap")
        sent = 0
        while sent < len(body):
            if time.monotonic() >= deadline:
                raise BenchmarkError("mcp_timeout", "MCP server did not consume the request")
            try:
                sent += os.write(self.process.stdin.fileno(), body[sent:])
            except BlockingIOError:
                time.sleep(0.005)
            except (BrokenPipeError, OSError) as error:
                raise BenchmarkError("mcp_unavailable", "MCP server closed its input") from error

    def request(self, method: str, params: dict) -> dict:
        self.next_id += 1
        expected_id = self.next_id
        deadline = time.monotonic() + self.timeout
        self._write({"jsonrpc": "2.0", "id": expected_id, "method": method, "params": params}, deadline)
        received = len(self.pending)
        stderr_bytes = 0
        while True:
            while b"\n" in self.pending:
                line, _, rest = self.pending.partition(b"\n")
                self.pending = bytearray(rest)
                try:
                    event = parse_json(bytes(line).decode("utf-8").encode("utf-8"))
                except (ValueError, UnicodeError) as error:
                    raise BenchmarkError("mcp_protocol", "MCP server emitted invalid JSON") from error
                if event.get("jsonrpc") != "2.0":
                    raise BenchmarkError("mcp_protocol", "invalid MCP envelope")
                if "method" in event:
                    if "id" in event:
                        # A research query cannot grant sampling, roots or
                        # other server-to-client capabilities.
                        self._write({"jsonrpc": "2.0", "id": event["id"],
                                     "error": {"code": -32601, "message": "Client method unavailable"}}, deadline)
                    continue
                if type(event.get("id")) is not int or event["id"] != expected_id:
                    raise BenchmarkError("mcp_protocol", "unexpected MCP response ID")
                if "error" in event:
                    raise BenchmarkError("mcp_remote_error", "MCP query returned a protocol error")
                if not isinstance(event.get("result"), dict):
                    raise BenchmarkError("mcp_protocol", "MCP response lacks a result object")
                return event["result"]
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise BenchmarkError("mcp_timeout", "MCP query exceeded its deadline")
            if not self.selector.get_map():
                raise BenchmarkError("mcp_unavailable", "MCP server exited before responding")
            for key, _ in self.selector.select(min(remaining, 0.05)):
                try:
                    chunk = os.read(key.fileobj.fileno(), 65536)
                except BlockingIOError:
                    continue
                if not chunk:
                    self.selector.unregister(key.fileobj)
                    continue
                if key.data == "stderr":
                    stderr_bytes += len(chunk)
                    if stderr_bytes > 32 * 1024:
                        raise BenchmarkError("mcp_output_limit", "MCP diagnostics exceeded their byte cap")
                else:
                    received += len(chunk)
                    if received > self.output_limit:
                        raise BenchmarkError("mcp_output_limit", "MCP query output exceeded its byte cap")
                    self.pending.extend(chunk)

    def catalog(self, names: list[str]) -> tuple[set[str], dict[str, dict]]:
        if not isinstance(names, list) or len(names) > 8 or not _catalog_names(names):
            raise BenchmarkError("invalid_arguments", "expected up to eight distinct tool names")
        try:
            capabilities = self._initialize_result.get("capabilities", {})
            experimental = capabilities.get("experimental", {}) if isinstance(capabilities, dict) else None
            if not isinstance(experimental, dict):
                raise BenchmarkError("mcp_protocol", "invalid native capabilities")
            selective = (CATALOG_KEY in experimental
                         and _catalog_version(experimental[CATALOG_KEY]) == CATALOG_VERSION)
            params = {"_meta": {CATALOG_KEY: {"version": CATALOG_VERSION, "names": names}}} if selective else {}
            return _catalog_result(self.request("tools/list", params), names, selective)
        except OSError as error:
            self.close()
            raise BenchmarkError("mcp_unavailable", "cannot read native tool catalog") from error
        except BenchmarkError:
            self.close()
            raise

    def call(self, name: str, arguments: dict) -> dict:
        return self.request("tools/call", {"name": name, "arguments": arguments})

    def close(self) -> None:
        self.selector.close()
        if self.process is not None:
            self.process.kill()
            self.process.wait()
            for stream in (self.process.stdin, self.process.stdout, self.process.stderr):
                stream.close()

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.close()
