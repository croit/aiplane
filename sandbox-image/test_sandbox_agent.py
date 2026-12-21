#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright (C) 2026 croit GmbH
"""Tests for `sandbox-image/sandbox-agent`: the stdin job marshaller and the
long-running `serve` HTTP mode.

The agent has no `.py` suffix (it is an image executable), so it is loaded by
path. Serve-mode tests run the real server in-process on port 0 against temp
directories, over real HTTP; the stdin test runs the real file as a subprocess.
`mise run test-sandbox-agent` runs this module.
"""

import base64
import http.client
import importlib.machinery
import importlib.util
import json
import os
import re
import shutil
import socket
import subprocess
import tempfile
import threading
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
AGENT_PATH = os.path.join(HERE, "sandbox-agent")
# The workspace operation fixture the Rust tests of the runner also use:
# one bare operation, exactly what the runner forwards to /workspace.
ROOT = os.path.dirname(HERE)
FIXTURE_PATH = os.path.join(ROOT, "crates", "sandbox-runner", "tests", "fixtures", "workspace-operation.json")

# Mirrors shared::sandbox::MAX_RUN_REQUEST_BYTES.
MAX_BODY = 96 * 1024 * 1024
AGENT_ID = "12345678-1234-4234-8234-123456789abc"
MODIFIED_AT = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$")


def load_agent():
    """A fresh module object per call, so each test gets its own globals."""
    loader = importlib.machinery.SourceFileLoader("sandbox_agent_under_test", AGENT_PATH)
    spec = importlib.util.spec_from_file_location(loader.name, AGENT_PATH, loader=loader)
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


def workspace_request(operation):
    """The bare workspace operation the runner forwards: the runner enforces
    the identity, so the actor receives the operation alone."""
    return operation


class ServeTest(unittest.TestCase):
    """HTTP-mode tests against a server started in-process on port 0."""

    def setUp(self):
        self.agent = load_agent()
        self.work = tempfile.TemporaryDirectory(prefix="agent-work-")
        self.workspace = tempfile.TemporaryDirectory(prefix="agent-ws-")
        # The 50 MiB file cap and the 10 000-entry scan budget are lowered so
        # the tests stay finite and fast; the defaults are the runner's.
        self.server = self.start_server(max_file_bytes=64, scan_limit=8)

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=10)
        self.assertFalse(self.thread.is_alive(), "the serve thread did not stop")
        self.workspace.cleanup()
        self.work.cleanup()

    def start_server(self, **limits):
        server = self.agent.make_server(
            self.work.name,
            self.workspace.name,
            0,
            host="127.0.0.1",
            **limits,
        )
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.thread = thread
        self.addCleanup(thread.join, 10)
        return server

    @property
    def port(self):
        return self.server.server_address[1]

    # -- helpers ---------------------------------------------------------

    def post(self, path, payload, headers=None):
        body = payload
        if not isinstance(body, bytes):
            body = json.dumps(body).encode("utf-8")
        status, header_items, data = self.request("POST", path, body, headers)
        return status, dict(header_items), data

    def get(self, path):
        status, header_items, data = self.request("GET", path, None)
        return status, dict(header_items), data

    def request(self, method, path, body=None, headers=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=15)
        try:
            conn.request(method, path, body=body, headers=headers or {})
            response = conn.getresponse()
            return response.status, response.getheaders(), response.read()
        finally:
            conn.close()

    def raw_request(self, method, path, headers, body=b""):
        """Send a request line and headers plus whatever body is given, and read
        the answer until the actor closes the connection, so a refusal that must
        not read a body cannot be satisfied by one."""
        lines = [f"{method} {path} HTTP/1.1", f"Host: 127.0.0.1:{self.port}"]
        lines += [f"{name}: {value}" for name, value in headers.items()]
        lines += ["Connection: close", "", ""]
        with socket.create_connection(("127.0.0.1", self.port), timeout=15) as sock:
            sock.sendall("\r\n".join(lines).encode("ascii") + body)
            chunks = []
            while True:
                chunk = sock.recv(65536)
                if not chunk:
                    break
                chunks.append(chunk)
        data = b"".join(chunks)
        head, _, response_body = data.partition(b"\r\n\r\n")
        status = int(head.split(b" ", 2)[1])
        return status, response_body

    def error_envelope(self, status, data, code, error_type):
        self.assertEqual(400 <= status < 600, True, data)
        payload = json.loads(data)
        self.assertEqual(sorted(payload), ["error"])
        self.assertEqual(payload["error"]["code"], code)
        self.assertEqual(payload["error"]["type"], error_type)
        self.assertTrue(payload["error"]["message"], "a message that says what to do")

    def workspace_op(self, operation):
        return self.post("/workspace", operation)

    def write_file(self, path, content):
        status, _, data = self.workspace_op(
            {
                "kind": "write",
                "path": path,
                "content_b64": base64.b64encode(content).decode("ascii"),
            }
        )
        self.assertEqual(status, 204, data)

    def list_entries(self, path="", after=None):
        status, _, data = self.workspace_op({"kind": "list", "path": path, "after": after})
        self.assertEqual(status, 200, data)
        return json.loads(data)

    # -- health and routing ----------------------------------------------

    def test_healthz_reports_ok(self):
        status, headers, data = self.get("/healthz")
        self.assertEqual(status, 200)
        self.assertEqual(headers["Content-Type"], "application/json")
        self.assertEqual(json.loads(data), {"status": "ok"})

    def test_unknown_path_is_a_404_envelope(self):
        status, _, data = self.get("/nope")
        self.assertEqual(status, 404)
        self.error_envelope(status, data, "not_found", "invalid_request_error")

    def test_get_on_a_post_route_is_a_405_envelope(self):
        status, _, data = self.get("/run")
        self.assertEqual(status, 405)
        self.error_envelope(status, data, "method_not_allowed", "invalid_request_error")

    def test_post_on_the_get_route_is_a_405_envelope(self):
        status, _, data = self.post("/healthz", {})
        self.assertEqual(status, 405)
        self.error_envelope(status, data, "method_not_allowed", "invalid_request_error")

    def test_a_chunked_body_is_refused_with_411(self):
        status, body = self.raw_request(
            "POST", "/run", {"Transfer-Encoding": "chunked"}
        )
        self.assertEqual(status, 411)
        self.error_envelope(status, body, "length_required", "invalid_request_error")

    # -- POST /run --------------------------------------------------------

    def run_job(self, payload):
        status, headers, data = self.post("/run", payload)
        self.assertEqual(status, 200, data)
        self.assertEqual(headers["Content-Type"], "application/json")
        return json.loads(data)

    def test_run_returns_inline_artifacts_and_leaves_no_scratch(self):
        response = self.run_job(
            {
                "language": "python",
                "code": "print('in=' + open('data.txt').read()); "
                "open('out.txt','w').write('hi')",
                "files": [
                    {"name": "data.txt", "content_b64": base64.b64encode(b"foo").decode()}
                ],
            }
        )
        self.assertEqual(response["exit_code"], 0, response["stderr"])
        self.assertIn("in=foo", response["stdout"])
        artifacts = {a["name"]: a for a in response["artifacts"]}
        self.assertIn("out.txt", artifacts)
        self.assertEqual(base64.b64decode(artifacts["out.txt"]["content_b64"]), b"hi")
        self.assertEqual(artifacts["out.txt"]["size"], 2)
        self.assertNotIn("data.txt", artifacts, "a staged input is not an output")
        self.assertEqual(os.listdir(self.work.name), [], "the scratch dir is removed")

    def test_run_accepts_a_workspace_scope_and_ignores_it(self):
        response = self.run_job(
            {
                "language": "bash",
                "code": "echo hi",
                "workspace": {
                    "workspace": {"owner_user_id": "person", "agent_id": AGENT_ID},
                    "turn_id": "turn",
                    "purpose": "workspace",
                    "environment": True,
                },
            }
        )
        self.assertEqual(response["exit_code"], 0)
        self.assertIn("hi", response["stdout"])

    def test_run_with_an_unsupported_language_is_a_400_envelope(self):
        status, _, data = self.post("/run", {"language": "ruby", "code": "puts 1"})
        self.assertEqual(status, 400)
        self.error_envelope(status, data, "bad_request", "invalid_request_error")

    def test_run_with_malformed_json_is_a_400_envelope(self):
        status, _, data = self.post("/run", b"{not json")
        self.assertEqual(status, 400)
        self.error_envelope(status, data, "bad_request", "invalid_request_error")

    def test_run_with_a_json_array_is_a_400_envelope(self):
        status, _, data = self.post("/run", b"[1,2,3]")
        self.assertEqual(status, 400)
        self.error_envelope(status, data, "bad_request", "invalid_request_error")

    def test_run_with_a_wrong_typed_field_is_a_400_envelope(self):
        for payload in (
            {"language": "python", "code": 5},
            {"language": "python", "code": "", "files": "data.txt"},
            {"language": "python", "code": "", "timeout_secs": "30"},
            {"language": 7, "code": ""},
        ):
            with self.subTest(payload=payload):
                status, _, data = self.post("/run", payload)
                self.assertEqual(status, 400, data)
                self.error_envelope(status, data, "bad_request", "invalid_request_error")

    def test_a_declared_length_over_the_cap_is_refused_before_reading(self):
        status, body = self.raw_request(
            "POST",
            "/run",
            {"Content-Length": str(MAX_BODY + 1)},
        )
        self.assertEqual(status, 413)
        self.error_envelope(status, body, "payload_too_large", "invalid_request_error")

    def test_a_lying_content_length_is_bounded_by_the_declaration(self):
        """Declared 10 bytes, sent far more: only the declared prefix is read, so
        a client that lies cannot make the actor buffer what it sends."""
        status, body = self.raw_request(
            "POST", "/run", {"Content-Length": "10"}, b'{"language":"python"}'
        )
        self.assertEqual(status, 400)
        self.error_envelope(status, body, "bad_request", "invalid_request_error")

    def test_run_is_serialised_one_at_a_time(self):
        """Two concurrent /run calls both succeed and neither leaves a scratch dir."""
        results = []

        def one():
            results.append(self.run_job({"language": "bash", "code": "sleep 0.2; echo ok"}))

        threads = [threading.Thread(target=one) for _ in range(2)]
        for thread in threads:
            thread.start()
        for thread in threads:
            thread.join(timeout=30)
        self.assertEqual(len(results), 2)
        for response in results:
            self.assertIn("ok", response["stdout"])
        self.assertEqual(os.listdir(self.work.name), [])

    # -- POST /workspace: list -------------------------------------------

    def test_list_sorts_entries_and_reports_their_fields(self):
        self.write_file("b.txt", b"hello")
        self.write_file("a.txt", b"x")
        listing = self.list_entries("")
        self.assertEqual([e["name"] for e in listing["entries"]], ["a.txt", "b.txt"])
        self.assertEqual(listing["next_cursor"], None)
        self.assertEqual(listing["busy"], False)
        first = listing["entries"][0]
        self.assertEqual(sorted(first), ["kind", "modified_at", "name", "size_bytes"])
        self.assertEqual(first["kind"], "file")
        self.assertEqual(first["size_bytes"], 1)
        self.assertRegex(first["modified_at"], MODIFIED_AT)
        self.assertEqual(listing["entries"][1]["size_bytes"], 5)

    def test_list_pages_with_a_cursor(self):
        server = self.start_server(page_size=2)
        try:
            for name in ("one", "two", "three"):
                status, _, data = self.post_to(server, "/workspace", {
                    "kind": "write",
                    "path": name,
                    "content_b64": base64.b64encode(b"x").decode(),
                })
                self.assertEqual(status, 204, data)
            page = json.loads(self.post_to(server, "/workspace", {"kind": "list", "path": "", "after": None})[2])
            self.assertEqual([e["name"] for e in page["entries"]], ["one", "three"])
            self.assertEqual(page["next_cursor"], "three")
            page = json.loads(self.post_to(server, "/workspace", {"kind": "list", "path": "", "after": "three"})[2])
            self.assertEqual([e["name"] for e in page["entries"]], ["two"])
            self.assertEqual(page["next_cursor"], None)
        finally:
            server.shutdown()
            server.server_close()

    def post_to(self, server, path, payload):
        conn = http.client.HTTPConnection("127.0.0.1", server.server_address[1], timeout=15)
        try:
            conn.request("POST", path, body=json.dumps(payload).encode("utf-8"))
            response = conn.getresponse()
            return response.status, response.getheaders(), response.read()
        finally:
            conn.close()

    def test_list_of_a_missing_directory_is_a_404(self):
        status, _, data = self.workspace_op({"kind": "list", "path": "gone", "after": None})
        self.assertEqual(status, 404)
        self.error_envelope(status, data, "not_found", "invalid_request_error")

    def test_list_rejects_a_cursor_that_is_not_one_component(self):
        status, _, data = self.workspace_op(
            {"kind": "list", "path": "", "after": "../escape"}
        )
        self.assertEqual(status, 400)
        self.error_envelope(status, data, "bad_request", "invalid_request_error")

    def test_list_refuses_a_directory_over_the_scan_budget(self):
        for index in range(9):
            self.write_file(f"f{index}", b"x")
        status, _, data = self.workspace_op({"kind": "list", "path": "", "after": None})
        self.assertEqual(status, 503)
        self.error_envelope(status, data, "unavailable", "server_error")

    def test_list_refuses_a_symlink_entry(self):
        os.symlink("/etc/passwd", os.path.join(self.workspace.name, "link"))
        status, _, data = self.workspace_op({"kind": "list", "path": "", "after": None})
        self.assertEqual(status, 409)
        self.error_envelope(status, data, "conflict", "invalid_request_error")

    def test_the_shared_workspace_operation_fixture_is_accepted(self):
        with open(FIXTURE_PATH, "r", encoding="utf-8") as handle:
            fixture = handle.read()
        status, _, data = self.post("/workspace", fixture.encode("utf-8"))
        self.assertEqual(status, 200, data)
        page = json.loads(data)
        self.assertEqual(page["entries"], [])
        self.assertEqual(page["next_cursor"], None)
        self.assertEqual(page["busy"], False)

    # -- POST /workspace: read and write ---------------------------------

    def test_write_then_read_round_trips_bytes(self):
        payload = bytes(range(32)) * 2
        status, _, data = self.workspace_op({"kind": "create_folder", "path": "notes"})
        self.assertEqual(status, 204, data)
        status, _, data = self.post(
            "/workspace",
            {
                "kind": "write",
                "path": "notes/result.bin",
                "content_b64": base64.b64encode(payload).decode(),
            },
        )
        self.assertEqual(status, 204, data)
        status, headers, data = self.workspace_op({"kind": "read", "path": "notes/result.bin"})
        self.assertEqual(status, 200)
        self.assertEqual(headers["Content-Type"], "application/octet-stream")
        self.assertEqual(data, payload)

    def test_read_of_a_missing_file_is_a_404(self):
        status, _, data = self.workspace_op({"kind": "read", "path": "missing.txt"})
        self.assertEqual(status, 404)
        self.error_envelope(status, data, "not_found", "invalid_request_error")

    def test_read_of_a_file_over_the_cap_is_a_413(self):
        # Written by the environment's own code, not through the API: the write
        # path refuses an oversized body, so it is the read cap that has to stop
        # a large file coming back over the socket.
        with open(os.path.join(self.workspace.name, "big.bin"), "wb") as handle:
            handle.write(b"y" * 65)
        status, _, data = self.workspace_op({"kind": "read", "path": "big.bin"})
        self.assertEqual(status, 413)
        self.error_envelope(status, data, "payload_too_large", "invalid_request_error")

    def test_write_over_the_cap_is_a_413(self):
        status, _, data = self.workspace_op(
            {
                "kind": "write",
                "path": "big.bin",
                "content_b64": base64.b64encode(b"y" * 65).decode(),
            }
        )
        self.assertEqual(status, 413)
        self.error_envelope(status, data, "payload_too_large", "invalid_request_error")

    def test_write_with_invalid_base64_is_a_400(self):
        status, _, data = self.workspace_op(
            {"kind": "write", "path": "x.bin", "content_b64": "!!!!"}
        )
        self.assertEqual(status, 400)
        self.error_envelope(status, data, "bad_request", "invalid_request_error")

    def test_read_of_a_symlink_is_a_409(self):
        os.symlink("/etc/passwd", os.path.join(self.workspace.name, "link"))
        status, _, data = self.workspace_op({"kind": "read", "path": "link"})
        self.assertEqual(status, 409)
        self.error_envelope(status, data, "conflict", "invalid_request_error")

    def test_write_over_a_symlink_is_a_409(self):
        os.symlink("/etc/passwd", os.path.join(self.workspace.name, "link"))
        status, _, data = self.workspace_op(
            {
                "kind": "write",
                "path": "link",
                "content_b64": base64.b64encode(b"nope").decode(),
            }
        )
        self.assertEqual(status, 409)
        self.error_envelope(status, data, "conflict", "invalid_request_error")

    def test_remove_of_a_symlink_is_a_409(self):
        os.symlink("/etc/passwd", os.path.join(self.workspace.name, "link"))
        status, _, data = self.workspace_op({"kind": "remove", "path": "link"})
        self.assertEqual(status, 409)
        self.error_envelope(status, data, "conflict", "invalid_request_error")

    # -- POST /workspace: folders and removal ----------------------------

    def test_create_folder_then_list_reports_a_directory(self):
        status, _, data = self.workspace_op({"kind": "create_folder", "path": "docs"})
        self.assertEqual(status, 204, data)
        listing = self.list_entries("")
        self.assertEqual(
            [e["kind"] for e in listing["entries"] if e["name"] == "docs"], ["directory"]
        )
        self.assertIsNone(
            next(e for e in listing["entries"] if e["name"] == "docs")["size_bytes"]
        )

    def test_create_folder_twice_is_a_409(self):
        self.workspace_op({"kind": "create_folder", "path": "docs"})
        status, _, data = self.workspace_op({"kind": "create_folder", "path": "docs"})
        self.assertEqual(status, 409)
        self.error_envelope(status, data, "conflict", "invalid_request_error")

    def test_create_folder_under_a_missing_parent_is_a_404(self):
        status, _, data = self.workspace_op({"kind": "create_folder", "path": "gone/docs"})
        self.assertEqual(status, 404)
        self.error_envelope(status, data, "not_found", "invalid_request_error")

    def test_remove_deletes_a_file_then_an_empty_directory(self):
        status, _, data = self.workspace_op({"kind": "create_folder", "path": "docs"})
        self.assertEqual(status, 204, data)
        self.write_file("docs/a.txt", b"a")
        status, _, data = self.workspace_op({"kind": "remove", "path": "docs"})
        self.assertEqual(status, 409, data)  # ENOTEMPTY
        self.workspace_op({"kind": "remove", "path": "docs/a.txt"})
        status, _, data = self.workspace_op({"kind": "remove", "path": "docs"})
        self.assertEqual(status, 204, data)
        self.assertEqual(self.list_entries("")["entries"], [])

    def test_remove_of_a_missing_path_is_a_404(self):
        status, _, data = self.workspace_op({"kind": "remove", "path": "gone"})
        self.assertEqual(status, 404)
        self.error_envelope(status, data, "not_found", "invalid_request_error")

    # -- POST /workspace: path rules and envelope ------------------------

    def test_traversal_and_absolute_paths_are_400(self):
        operations = [
            {"kind": "read", "path": "../secret"},
            {"kind": "read", "path": "a/../b"},
            {"kind": "read", "path": "/etc/passwd"},
            {"kind": "read", "path": "./x"},
            {"kind": "read", "path": "a//b"},
            {"kind": "read", "path": "a/"},
            {"kind": "read", "path": ""},
            {"kind": "write", "path": "..", "content_b64": "eA=="},
            {"kind": "create_folder", "path": "/tmp"},
            {"kind": "remove", "path": ".."},
            {"kind": "list", "path": "..", "after": None},
            {"kind": "read", "path": "a\0b"},
            {"kind": "read", "path": "x" * 4097},
            {"kind": "read", "path": "/".join(["a"] * 33)},
        ]
        for operation in operations:
            with self.subTest(operation=operation):
                status, _, data = self.workspace_op(operation)
                self.assertEqual(status, 400, data)
                self.error_envelope(status, data, "bad_request", "invalid_request_error")

    def test_missing_path_field_is_a_400(self):
        status, _, data = self.workspace_op({"kind": "read"})
        self.assertEqual(status, 400)
        self.error_envelope(status, data, "bad_request", "invalid_request_error")

    def test_unknown_operation_kind_is_a_400(self):
        status, _, data = self.workspace_op({"kind": "teleport", "path": "x"})
        self.assertEqual(status, 400)
        self.error_envelope(status, data, "bad_request", "invalid_request_error")

    def test_a_workspace_wrapper_is_refused(self):
        # The contract is the bare operation: the runner strips the
        # identity, so a body that still wraps is not an operation.
        for payload in (
            {"operation": {"kind": "read", "path": "x"}},
            {"workspace": {"owner_user_id": "p", "agent_id": AGENT_ID}},
            {"workspace": "person", "operation": {"kind": "read", "path": "x"}},
            {
                "workspace": {"owner_user_id": "p", "agent_id": AGENT_ID, "host_path": "/etc"},
                "operation": {"kind": "read", "path": "x"},
            },
            {
                "workspace": {"owner_user_id": "p", "agent_id": AGENT_ID},
                "operation": {"kind": "read", "path": "x"},
                "unexpected": True,
            },
        ):
            with self.subTest(payload=payload):
                status, _, data = self.post("/workspace", payload)
                self.assertEqual(status, 400, data)
                self.error_envelope(status, data, "bad_request", "invalid_request_error")

    def test_retire_is_refused_as_the_runners_operation(self):
        status, _, data = self.workspace_op({"kind": "retire"})
        self.assertEqual(status, 400)
        self.error_envelope(status, data, "bad_request", "invalid_request_error")
        self.assertIn("environment", json.loads(data)["error"]["message"].lower())

    # -- busy --------------------------------------------------------------

    def test_a_held_run_lock_blocks_writes_but_not_reads(self):
        self.write_file("keep.txt", b"keep")
        lock = self.server.run_lock
        lock.acquire()
        try:
            status, _, data = self.workspace_op(
                {
                    "kind": "write",
                    "path": "keep.txt",
                    "content_b64": base64.b64encode(b"new").decode(),
                }
            )
            self.assertEqual(status, 409)
            self.error_envelope(status, data, "conflict", "invalid_request_error")
            for operation in (
                {"kind": "create_folder", "path": "docs"},
                {"kind": "remove", "path": "keep.txt"},
            ):
                with self.subTest(operation=operation):
                    status, _, data = self.workspace_op(operation)
                    self.assertEqual(status, 409, data)
            self.assertEqual(self.list_entries("")["busy"], True)
            status, _, data = self.workspace_op({"kind": "read", "path": "keep.txt"})
            self.assertEqual(status, 200, data)
            self.assertEqual(data, b"keep")
        finally:
            lock.release()
        self.assertEqual(self.list_entries("")["busy"], False)

    def test_workspace_persists_across_runs(self):
        self.write_file("note.md", b"# kept")
        response = self.run_job(
            {"language": "bash", "code": "cat note.md 2>&1 || echo 'not mounted'"}
        )
        self.assertEqual(response["exit_code"], 0)
        listing = self.list_entries("")
        self.assertEqual([e["name"] for e in listing["entries"]], ["note.md"])


class StdinModeTest(unittest.TestCase):
    """The container entrypoint path: one RunRequest on stdin, one RunResponse
    on stdout, unchanged by the serve mode."""

    def run_agent(self, request, env=None):
        child_env = {**os.environ, "SANDBOX_AGENT_WORK": self.work}
        child_env.update(env or {})
        return subprocess.run(
            ["python3", "-I", AGENT_PATH],
            input=json.dumps(request).encode("utf-8"),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=child_env,
            timeout=60,
        )

    def setUp(self):
        self.work = tempfile.mkdtemp(prefix="agent-stdin-")
        self.addCleanup(shutil.rmtree, self.work, True)

    def test_a_job_returns_a_run_response_with_the_contract_keys(self):
        result = self.run_agent(
            {
                "language": "python",
                "code": "open('out.txt','w').write('hi'); print('hello')",
                "files": [
                    {"name": "data.txt", "content_b64": base64.b64encode(b"foo").decode()}
                ],
            }
        )
        self.assertEqual(result.returncode, 0, result.stderr.decode())
        response = json.loads(result.stdout)
        for key in (
            "exit_code",
            "stdout",
            "stderr",
            "artifacts",
            "duration_ms",
            "timed_out",
            "output_truncated",
        ):
            self.assertIn(key, response)
        self.assertEqual(response["exit_code"], 0, response["stderr"])
        self.assertIn("hello", response["stdout"])
        artifacts = {a["name"]: a for a in response["artifacts"]}
        self.assertEqual(base64.b64decode(artifacts["out.txt"]["content_b64"]), b"hi")
        self.assertNotIn("data.txt", artifacts)
        # Stdin mode still has no HTTP listener and never writes to the work root's parent.
        self.assertEqual(sorted(os.listdir(self.work)), ["data.txt", "out.txt"])

    def test_an_unsupported_language_is_a_clean_rejection(self):
        result = self.run_agent({"language": "ruby", "code": "puts 1"})
        self.assertEqual(result.returncode, 0, result.stderr.decode())
        response = json.loads(result.stdout)
        self.assertEqual(response["exit_code"], 2)
        self.assertIn("unsupported language", response["stderr"])
        self.assertEqual(response["artifacts"], [])

    def test_an_unsafe_input_filename_is_a_clean_rejection(self):
        result = self.run_agent(
            {
                "language": "python",
                "code": "pass",
                "files": [{"name": "../escape", "content_b64": ""}],
            }
        )
        response = json.loads(result.stdout)
        self.assertEqual(response["exit_code"], 2)
        self.assertIn("unsafe input filename", response["stderr"])

    def test_a_nul_in_an_input_filename_is_a_clean_rejection(self):
        result = self.run_agent(
            {
                "language": "python",
                "code": "pass",
                "files": [{"name": "a\x00b", "content_b64": ""}],
            }
        )
        response = json.loads(result.stdout)
        self.assertEqual(response["exit_code"], 2)
        self.assertIn("unsafe input filename", response["stderr"])

    def test_an_input_never_writes_through_a_planted_symlink(self):
        outside = tempfile.NamedTemporaryFile(delete=False)
        outside.write(b"untouched")
        outside.close()
        self.addCleanup(os.remove, outside.name)
        os.symlink(outside.name, os.path.join(self.work, "data.txt"))
        result = self.run_agent(
            {
                "language": "python",
                "code": "pass",
                "files": [
                    {"name": "data.txt", "content_b64": base64.b64encode(b"x").decode()}
                ],
            }
        )
        response = json.loads(result.stdout)
        self.assertEqual(response["exit_code"], 2)
        self.assertIn("unsafe input filename", response["stderr"])
        with open(outside.name, "rb") as handle:
            self.assertEqual(handle.read(), b"untouched")

    def test_an_input_never_writes_through_a_symlink_inside_the_work_dir(self):
        with open(os.path.join(self.work, "results.csv"), "wb") as handle:
            handle.write(b"untouched")
        os.symlink("results.csv", os.path.join(self.work, "data.txt"))
        result = self.run_agent(
            {
                "language": "python",
                "code": "pass",
                "files": [
                    {"name": "data.txt", "content_b64": base64.b64encode(b"x").decode()}
                ],
            }
        )
        response = json.loads(result.stdout)
        self.assertEqual(response["exit_code"], 2)
        with open(os.path.join(self.work, "results.csv"), "rb") as handle:
            self.assertEqual(handle.read(), b"untouched")

    def test_a_large_response_still_spills_to_a_temp_file(self):
        result = self.run_agent({"language": "python", "code": "print('X' * 200000)"})
        self.assertEqual(result.returncode, 0, result.stderr.decode())
        header = json.loads(result.stdout)
        self.assertIn("sandbox_response_file", header)
        with open(header["sandbox_response_file"], "rb") as handle:
            response = json.loads(handle.read())
        self.assertEqual(response["exit_code"], 0)
        self.addCleanup(os.remove, header["sandbox_response_file"])


class UsageTest(unittest.TestCase):
    def test_an_unknown_mode_is_a_usage_error(self):
        result = subprocess.run(
            ["python3", "-I", AGENT_PATH, "fly"],
            input=b"",
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=30,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn(b"usage", result.stderr.lower())

    def test_serve_rejects_a_non_numeric_port(self):
        result = subprocess.run(
            ["python3", "-I", AGENT_PATH, "serve", "--port", "http"],
            input=b"",
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=30,
        )
        self.assertEqual(result.returncode, 2)
        self.assertIn(b"usage", result.stderr.lower())


if __name__ == "__main__":
    unittest.main()
