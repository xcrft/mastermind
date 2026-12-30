"""Request bounds through a real initialized stdio MCP connection."""

from pathlib import Path
import json
import os
import sys
import tempfile
import unittest
from unittest.mock import patch

from evals.benchmark.artifacts import BenchmarkError
from evals.benchmark.mcp import McpClient


SERVER = r'''
import json, sys
catalog = json.loads(sys.argv[1]) if len(sys.argv) > 1 else None
initialized = False
calls = 0
for line in sys.stdin:
    request = json.loads(line)
    if request['method'] == 'notifications/initialized':
        initialized = True
        continue
    if request['method'] == 'initialize':
        result = {'protocolVersion': '2025-11-25', 'capabilities': {'tools': {}},
                  'serverInfo': {'name': 'request-bound-fixture', 'version': '1'}}
        if catalog:
            result["capabilities"].update(catalog["capabilities"])
    elif request['method'] == 'tools/list':
        assert initialized and request["params"] == catalog["params"]
        result = catalog["result"]
    else:
        assert initialized and request['method'] == 'tools/call'
        calls += 1
        result = {'arguments': request['params']['arguments'], 'calls': calls}
    print(json.dumps({'jsonrpc': '2.0', 'id': request['id'], 'result': result}), flush=True)
'''


@unittest.skipUnless(os.name == "posix", "requires POSIX stdio selectors")
class McpClientTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.cwd = Path(self.temp.name)
        self.command = [sys.executable, "-I", "-S", "-B", "-c", SERVER]

    def client(self, **kwargs):
        return McpClient(self.command, cwd=self.cwd, env={}, **kwargs)

    def catalog_client(self, capabilities, params, result):
        fixture = json.dumps(dict(capabilities=capabilities, params=params, result=result))
        return McpClient([*self.command, fixture], cwd=self.cwd, env={})

    def test_catalog_lists_only_requested_definitions_and_preserves_inventory(self):
        key = "io.github.xcrft/mmcg-catalog"
        inventory = ["mmcg_search", "mmcg_read", "mmcg_profile"]
        for names in ([], ["mmcg_read", "mmcg_search"]):
            tools = [{"name": name, "inputSchema": {"type": "object", "properties": {}}} for name in names]
            result = {"tools": tools, "_meta": {key: {"version": 1, "names": inventory}}}
            params = {"_meta": {key: {"version": 1, "names": names}}}
            with self.subTest(names=names), self.catalog_client(
                    {"experimental": {key: {"version": 1}}}, params, result) as client:
                available, selected = client.catalog(names)
                self.assertEqual(available, set(inventory))
                self.assertEqual(list(selected), names)
                self.assertEqual(list(selected.values()), tools)
                self.assertEqual(client.call("echo", {}), {"arguments": {}, "calls": 1})

    def test_legacy_and_unknown_versions_use_an_ordinary_list(self):
        tools = [{"name": name, "inputSchema": {"type": "object", "properties": {}}}
                 for name in ("mmcg_search", "mmcg_outline")]
        for capabilities in ({}, {"experimental": {"io.github.xcrft/mmcg-catalog": {"version": 2}}}):
            with self.subTest(capabilities=capabilities), self.catalog_client(
                    capabilities, {}, {"tools": tools}) as client:
                self.assertEqual(client.catalog(["mmcg_outline"]),
                                 ({"mmcg_search", "mmcg_outline"}, {"mmcg_outline": tools[1]}))

    def test_invalid_requests_fail_before_listing(self):
        with self.client() as client:
            for names in (None, {}, [None], [""], ["a b"], ["a", "a"], list("abcdefghi")):
                with self.subTest(names=names), self.assertRaises(BenchmarkError) as error:
                    client.catalog(names)
                self.assertEqual(error.exception.code, "invalid_arguments")
            self.assertEqual(client.call("echo", {})["calls"], 1)

    def test_malformed_advertisement_or_selective_reply_closes_without_full_retry(self):
        key = "io.github.xcrft/mmcg-catalog"
        names = ["mmcg_search", "mmcg_outline"]
        params = {"_meta": {key: {"version": 1, "names": names}}}
        tools = [{"name": name, "inputSchema": {"type": "object", "properties": {}}} for name in names]
        good = {"tools": tools, **params}
        for result in (
                {"tools": tools}, {**good, "nextCursor": "more"}, {**good, "_meta": []},
                {**good, "_meta": {key: {"version": True, "names": names}}},
                {**good, "_meta": {key: {"version": 2, "names": names}}},
                *({**good, "_meta": {key: {"version": 1, "names": inventory}}}
                  for inventory in (None, names[:1], names + names, names + [[]], names + [" "])),
                *({**good, "tools": bad} for bad in (
                    None, [None], tools[:1], tools[::-1], tools + tools, [tools[0], tools[0]],
                    [tools[0], {"name": names[1], "inputSchema": []}]))):
            with self.subTest(result=result), self.catalog_client(
                    {"experimental": {key: {"version": 1}}}, params, result) as client:
                with self.assertRaises(BenchmarkError) as error:
                    client.catalog(names)
                self.assertEqual(error.exception.code, "mcp_protocol")
                self.assertIsNotNone(client.process.poll())
                self.assertEqual(client.next_id, 2)
        for advertised in (None, {}, {"version": True}, {"version": "1"}):
            with self.subTest(advertised=advertised), self.catalog_client(
                    {"experimental": {key: advertised}}, {}, good) as client:
                with self.assertRaises(BenchmarkError) as error:
                    client.catalog(names)
                self.assertEqual(error.exception.code, "mcp_protocol")
                self.assertIsNotNone(client.process.poll())
                self.assertEqual(client.next_id, 1)

    def test_default_request_cap_rejects_large_payload_before_server_receives_it(self):
        with self.client() as client:
            with self.assertRaises(BenchmarkError) as caught:
                client.call("echo", {"text": "x" * (16 * 1024)})
            self.assertEqual(caught.exception.code, "mcp_request_limit")
            self.assertEqual(client.call("echo", {"text": "small"}),
                             {"arguments": {"text": "small"}, "calls": 1})

    def test_opt_in_roundtrips_large_utf8_payload_and_enforces_configured_byte_cap(self):
        arguments = {"text": "я" * (16 * 1024)}
        with self.client(request_limit=64 * 1024) as client:
            self.assertEqual(client.call("echo", arguments), {"arguments": arguments, "calls": 1})
            with self.assertRaises(BenchmarkError) as caught:
                client.call("echo", {"text": "я" * (32 * 1024)})
            self.assertEqual(caught.exception.code, "mcp_request_limit")
            self.assertEqual(client.call("echo", {}), {"arguments": {}, "calls": 2})

    def test_invalid_request_limits_do_not_start_a_child(self):
        for limit in (True, False, 0, -1, 4 * 1024 * 1024 + 1, 1.5, "65536", None):
            with self.subTest(limit=limit), patch("evals.benchmark.mcp.subprocess.Popen") as spawn:
                with self.assertRaises(BenchmarkError) as caught:
                    self.client(request_limit=limit)
                self.assertEqual(caught.exception.code, "invalid_limits")
                spawn.assert_not_called()

    def test_maximum_limit_accepts_initialization_and_reply_is_a_defensive_copy(self):
        with self.client(request_limit=4 * 1024 * 1024) as client:
            expected = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
                        "serverInfo": {"name": "request-bound-fixture", "version": "1"}}
            self.assertEqual(client.initialize_result, expected)
            reply = client.initialize_result
            reply["serverInfo"]["name"] = "changed"
            self.assertEqual(client.initialize_result, expected)
            with self.assertRaises(AttributeError):
                client.initialize_result = {}
            self.assertEqual(client.call("echo", {}), {"arguments": {}, "calls": 1})


if __name__ == "__main__":
    unittest.main()
