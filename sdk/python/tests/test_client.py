from datetime import date
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from threading import Thread
from types import ModuleType
import unittest
from unittest.mock import Mock, patch
from urllib import request

from quant_bench import QuantBench, QuantBenchError


class StubHandler(BaseHTTPRequestHandler):
    def handle_request(self):
        size = int(self.headers.get("Content-Length", "0"))
        body = json.loads(self.rfile.read(size)) if size else None
        self.server.requests.append((self.command, self.path, self.headers["Host"], body))
        status, headers, response = self.server.responses[(self.command, self.path)]
        if not isinstance(response, bytes):
            response = json.dumps(response).encode("utf-8")
        self.send_response(status)
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(response)))
        self.end_headers()
        self.wfile.write(response)

    do_GET = do_POST = handle_request

    def log_message(self, *args):
        pass


class QuantBenchTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory())).resolve()
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), StubHandler)
        self.addCleanup(self.server.server_close)
        self.server.responses = {}
        self.server.requests = []
        self.port = self.server.server_address[1]
        self.url = f"http://127.0.0.1:{self.port}"
        thread = Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.01})
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(self.server.shutdown)

    def respond(self, method, path, payload, status=200, **headers):
        self.server.responses[(method, path)] = (status, headers, payload)

    def daemon_metadata(self, state_dir, port):
        state_dir.mkdir(exist_ok=True)
        (state_dir / "daemon.json").write_text(json.dumps({
            "port": port,
            "host": "example.invalid",
            "url": "https://example.invalid:9",
        }), encoding="utf-8")

    def test_workspace_uses_custom_state_directory_and_loopback_without_proxies(self):
        (self.root / "quant-bench.toml").write_text(
            '[storage]\nstate_dir = "custom-state"\n', encoding="utf-8"
        )
        self.daemon_metadata(self.root / "custom-state", self.port)
        self.respond("GET", "/api/v1/workspace", {"root_dir": str(self.root / ".")})
        with patch.dict(os.environ, {
            "http_proxy": "http://127.0.0.1:1",
            "https_proxy": "http://127.0.0.1:1",
            "all_proxy": "http://127.0.0.1:1",
            "no_proxy": "",
        }), patch("quant_bench.client.request.build_opener", wraps=request.build_opener) as builder:
            client = QuantBench.connect(workspace=self.root)
            self.assertIsInstance(builder.call_args.args[0], request.ProxyHandler)
            self.assertEqual(builder.call_args.args[0].proxies, {})
        self.assertEqual(client.workspace, self.root)
        self.assertEqual(client.base_url, self.url)
        self.assertEqual(self.server.requests, [
            ("GET", "/api/v1/workspace", f"127.0.0.1:{self.port}", None),
        ])

    def test_workspace_defaults_state_directory_and_rejects_mismatched_root(self):
        self.daemon_metadata(self.root / ".quant-bench", self.port)
        self.respond("GET", "/api/v1/workspace", {"root_dir": str(self.root / "other")})
        with self.assertRaisesRegex(QuantBenchError, "does not match"):
            QuantBench.connect(workspace=self.root)

    def test_workspace_accepts_absolute_state_directory(self):
        state_dir = self.root / "absolute-state"
        (self.root / "quant-bench.toml").write_text(
            f"[storage]\nstate_dir = {json.dumps(str(state_dir))}\n", encoding="utf-8"
        )
        self.daemon_metadata(state_dir, self.port)
        self.respond("GET", "/api/v1/workspace", {"root_dir": str(self.root)})
        self.assertEqual(QuantBench.connect(workspace=self.root).workspace, self.root)

    def test_workspace_rejects_invalid_daemon_ports_before_http(self):
        for port in (0, -1, 65536, "17321", 17321.0, True, None):
            with self.subTest(port=port):
                self.daemon_metadata(self.root / ".quant-bench", port)
                with self.assertRaisesRegex(QuantBenchError, "invalid port"):
                    QuantBench.connect(workspace=self.root)
        self.assertEqual(self.server.requests, [])

    def test_connect_requires_exactly_one_target(self):
        with self.assertRaises(ValueError):
            QuantBench.connect()
        with self.assertRaises(ValueError):
            QuantBench.connect(workspace=self.root, url=self.url)
        self.assertEqual(QuantBench.connect(url=self.url + "/").base_url, self.url)

    def test_redirects_never_trigger_a_second_request(self):
        self.daemon_metadata(self.root / ".quant-bench", self.port)
        self.respond("GET", "/target", {"root_dir": str(self.root)})
        for status in (300, 301, 302, 303, 304, 305, 307, 308):
            with self.subTest(status=status):
                self.server.requests.clear()
                self.respond("GET", "/api/v1/workspace", b"", status, Location=self.url + "/target")
                with self.assertRaises(QuantBenchError) as rejected:
                    QuantBench.connect(workspace=self.root)
                self.assertEqual(rejected.exception.status_code, status)
                self.assertEqual([req[1] for req in self.server.requests], ["/api/v1/workspace"])

        client = QuantBench.connect(url=self.url)
        for status in (302, 303, 307, 308):
            with self.subTest(status=status):
                self.server.requests.clear()
                self.respond("POST", "/api/v1/runs/import", b"", status, Location=self.url + "/target")
                with self.assertRaises(QuantBenchError) as rejected:
                    client.save_run("Redirect")
                self.assertEqual(rejected.exception.status_code, status)
                self.assertEqual([(r[0], r[1]) for r in self.server.requests], [
                    ("POST", "/api/v1/runs/import"),
                ])

    def test_read_methods_send_get_requests(self):
        client = QuantBench.connect(url=self.url)
        self.respond("GET", "/api/v1/workspace", {"root_dir": str(self.root)})
        self.assertEqual(client.workspace_info(), {"root_dir": str(self.root)})
        for endpoint in ("sources", "universes", "factors", "runs"):
            expected = [{"id": endpoint}]
            self.respond("GET", f"/api/v1/{endpoint}", expected)
            self.assertEqual(getattr(client, endpoint)(), expected)

    def test_panel_posts_filters_and_reads_the_stream_with_metadata(self):
        client = QuantBench.connect(url=self.url)
        headers = {"Content-Type": "application/vnd.apache.arrow.stream"}
        try:
            import pyarrow as pa
            import pyarrow.ipc as ipc
        except ModuleNotFoundError:
            arrow = ModuleType("pyarrow")
            ipc = ModuleType("pyarrow.ipc")
            arrow.ipc = ipc
            table = Mock(schema=Mock(metadata={b"source_id": b"daily"}))
            raw = b"stream placeholder"

            def open_stream(response):
                self.assertEqual(response.read(), raw)
                return Mock(read_all=Mock(return_value=table))

            ipc.open_stream = open_stream
            self.enterContext(patch.dict(sys.modules, {"pyarrow": arrow, "pyarrow.ipc": ipc}))
        else:
            table = pa.table({
                "symbol": ["US:A"],
                "ts": pa.array([date(2024, 1, 2)], type=pa.date32()),
                "member": [True],
                "sector": [""],
            }).replace_schema_metadata({b"source_id": b"daily"})
            buf = pa.BufferOutputStream()
            with ipc.new_stream(buf, table.schema) as writer:
                writer.write_table(table)
            raw = buf.getvalue().to_pybytes()
        self.respond("POST", "/api/v1/panel", raw, **headers)

        with patch.object(client._opener, "open", wraps=client._opener.open) as opener:
            result = client.panel(
                "daily", "pit", start="2024-01-02", end="2024-01-31",
                fields=["sector"], extra_symbols=["US:B"], timeout=7.5,
            )
            self.assertEqual(opener.call_args.kwargs["timeout"], 7.5)
        self.assertEqual(result, table)
        self.assertEqual(result.schema.metadata, {b"source_id": b"daily"})
        self.assertEqual(self.server.requests[-1][-1], {
            "source_id": "daily", "universe_id": "pit",
            "start": "2024-01-02", "end": "2024-01-31",
            "fields": ["sector"], "extra_symbols": ["US:B"],
        })
        client.panel()
        self.assertEqual(self.server.requests[-1][-1], {
            "source_id": None, "universe_id": None, "start": None, "end": None,
            "fields": [], "extra_symbols": [],
        })

    def test_save_factor_writes_parquet_and_posts_the_artifact_contract(self):
        self.daemon_metadata(self.root / ".quant-bench", self.port)
        self.respond("GET", "/api/v1/workspace", {"root_dir": str(self.root)})
        self.respond("POST", "/api/v1/factors", {"id": "score-v1.2"}, 201)
        client = QuantBench.connect(workspace=self.root)
        try:
            import pyarrow as pa
            import pyarrow.parquet as pq
        except ModuleNotFoundError:
            arrow = ModuleType("pyarrow")
            pq = ModuleType("pyarrow.parquet")
            arrow.parquet = pq
            table = b"parquet placeholder"
            pq.write_table = lambda table, path: path.write_bytes(table)
            pq.read_table = Path.read_bytes
            self.enterContext(patch.dict(sys.modules, {"pyarrow": arrow, "pyarrow.parquet": pq}))
        else:
            table = pa.table({"date": ["2024-01-02"], "symbol": ["US:A"], "score": [0.5]})

        result = client.save_factor(
            "score-v1.2", Mock(to_arrow=Mock(return_value=table)),
            name="Score", tags=["research"], value_col="score",
        )
        self.assertEqual(result, {"id": "score-v1.2"})
        path = self.root / "artifacts" / "score-v1.2.parquet"
        self.assertEqual(pq.read_table(path), table)
        self.assertEqual(list(path.parent.iterdir()), [path])
        self.assertEqual(self.server.requests[-1][-1], {
            "id": "score-v1.2", "name": "Score", "description": "",
            "category": "custom", "tags": ["research"], "created_by": "python",
            "source": {
                "type": "artifact", "path": "artifacts/score-v1.2.parquet",
                "date_col": "date", "symbol_col": "symbol", "value_col": "score",
            },
        })

        url_client = QuantBench.connect(url=self.url)
        url_client.save_factor("score-v1.2", table, artifact_dir=self.root / "shared")
        expected_path = self.root / "shared" / "score-v1.2.parquet"
        self.assertEqual(pq.read_table(expected_path), table)
        self.assertEqual(self.server.requests[-1][-1]["source"]["path"], expected_path.as_posix())

    def test_save_factor_validates_paths_before_writing_or_sending(self):
        client = QuantBench.connect(url=self.url)
        for factor_id in ("", "../escape", "sub/file", "sub\\file", ".hidden", "a..b", "a:b", "含"):
            with self.subTest(factor_id=factor_id):
                with self.assertRaisesRegex(ValueError, "invalid factor_id"):
                    client.save_factor(factor_id, None, artifact_dir=self.root)
        with self.assertRaisesRegex(ValueError, "artifact_dir"):
            client.save_factor("valid", None)
        self.assertEqual(list(self.root.iterdir()), [])
        self.assertEqual(self.server.requests, [])

    def test_save_run_normalizes_nested_paths_and_preserves_request_options(self):
        self.respond("POST", "/api/v1/runs/import", {"run_id": "run_1"})
        client = QuantBench.connect(url=self.url)
        csv = self.root / "research.csv"
        csv.write_text("date,value\n2024-01-02,2\n", encoding="utf-8")
        # Use an existing relative path without changing the current directory.
        relative = os.path.relpath(csv)
        payload = {
            "window": {"in_sample": ["2024-01-02", "2024-01-31"]},
            "source_id": "daily", "universe_id": "pit", "strategy_id": "strategy",
            "parent_run_id": "run_0", "change_note": "new data", "created_by": "python",
        }
        weights = {"path": relative, "scale": "equal"}
        result = client.save_run("Run", payload, weights=weights, report="research")
        self.assertEqual(result, {"run_id": "run_1"})
        self.assertEqual(self.server.requests[-1][-1], {
            **payload, "name": "Run", "report": "research",
            "weights": {"path": str(csv), "scale": "equal"},
        })
        self.assertEqual(weights["path"], relative)

        client.save_run("Equity", payload, equity={"path": relative, "column": "value", "values": "equity"})
        self.assertEqual(self.server.requests[-1][-1]["equity"], {
            "path": str(csv), "column": "value", "values": "equity",
        })

    def test_http_error_uses_engine_message_and_status(self):
        client = QuantBench.connect(url=self.url)
        self.respond("POST", "/api/v1/runs/import", {"error": "window is required"}, 400)
        with self.assertRaisesRegex(QuantBenchError, "window is required") as error:
            client.save_run("Run")
        self.assertEqual(error.exception.status_code, 400)
        self.assertEqual(error.exception.message, "window is required")

        self.respond("GET", "/api/v1/runs", b"service unavailable", 503)
        with self.assertRaisesRegex(QuantBenchError, "service unavailable") as error:
            client.runs()
        self.assertEqual(error.exception.status_code, 503)
