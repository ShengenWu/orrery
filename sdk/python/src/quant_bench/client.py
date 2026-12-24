"""Access a running Orrery engine over HTTP."""

from __future__ import annotations

from collections.abc import Iterator, Sequence
from contextlib import contextmanager, suppress
from http.client import HTTPException
import json
import os
from pathlib import Path
import re
import shutil
from tempfile import NamedTemporaryFile
import tomllib
from typing import TYPE_CHECKING
from urllib import error, request
from urllib.parse import urlsplit
from uuid import uuid4

if TYPE_CHECKING:
    from pyarrow import RecordBatch, Table


class QuantBenchError(Exception):
    """A failed engine request or invalid daemon configuration."""

    def __init__(self, message: str, status_code: int | None = None):
        super().__init__(message)
        self.message = message
        self.status_code = status_code


class _NoRedirectHandler(request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


class QuantBench:
    """Client for a local workspace daemon or an explicit HTTP URL."""

    def __init__(self, base_url: str, timeout: float = 30.0):
        self.base_url = base_url.rstrip("/")
        self.timeout = timeout
        self.workspace: Path | None = None
        self._opener = request.build_opener(request.ProxyHandler({}), _NoRedirectHandler())

    @classmethod
    def connect(
        cls,
        workspace: str | Path | None = None,
        url: str | None = None,
        timeout: float = 30.0,
    ) -> QuantBench:
        """Discover a workspace's loopback daemon or use an explicit URL."""
        if (workspace is None) == (url is None):
            raise ValueError("give exactly one of workspace or url")
        if url is not None:
            parsed_url = urlsplit(url)
            if parsed_url.scheme not in {"http", "https"} or not parsed_url.netloc:
                raise ValueError("url must be an HTTP or HTTPS URL")
            return cls(url, timeout)

        root = Path(workspace).resolve()
        config_path = root / "quant-bench.toml"
        try:
            try:
                with config_path.open("rb") as config_file:
                    config = tomllib.load(config_file)
            except FileNotFoundError:
                config = {}
            storage = config.get("storage", {})
            if not isinstance(storage, dict):
                raise ValueError("storage must be a TOML table")
            state_dir = (root / storage.get("state_dir", ".quant-bench")).resolve()
        except (OSError, TypeError, ValueError) as exc:
            raise QuantBenchError(f"could not read workspace config {config_path}: {exc}") from exc

        daemon_path = state_dir / "daemon.json"
        try:
            daemon = json.loads(daemon_path.read_text(encoding="utf-8"))
        except (OSError, ValueError) as exc:
            raise QuantBenchError(f"could not read daemon metadata {daemon_path}: {exc}") from exc
        port = daemon.get("port") if isinstance(daemon, dict) else None
        if type(port) is not int or not 1 <= port <= 65535:
            raise QuantBenchError(f"invalid port in {daemon_path}")

        client = cls(f"http://127.0.0.1:{port}", timeout)
        info = client._json("GET", "/api/v1/workspace", timeout=min(timeout, 2.0))
        daemon_root = info.get("root_dir") if isinstance(info, dict) else None
        try:
            matches = isinstance(daemon_root, str) and bool(daemon_root) and Path(daemon_root).resolve() == root
        except (OSError, ValueError, RuntimeError):
            matches = False
        if not matches:
            raise QuantBenchError(f"daemon workspace root {daemon_root!r} does not match {str(root)!r}")
        client.workspace = root
        return client

    @contextmanager
    def _request(self, method, path, payload=None, *, timeout=None):
        req = request.Request(
            self.base_url + path,
            data=json.dumps(payload).encode("utf-8") if payload is not None else None,
            headers={"Content-Type": "application/json"} if payload is not None else {},
            method=method,
        )
        try:
            with self._opener.open(req, timeout=self.timeout if timeout is None else timeout) as response:
                yield response
        except error.HTTPError as exc:
            with exc:
                message = str(exc.reason)
                try:
                    body = exc.read().decode("utf-8", errors="replace").strip()
                    message = body or message
                    details = json.loads(body)
                    if isinstance(details, dict) and isinstance(details.get("error"), str):
                        message = details["error"]
                except (OSError, HTTPException, ValueError):
                    pass
            raise QuantBenchError(message, status_code=exc.code) from exc
        except error.URLError as exc:
            raise QuantBenchError(str(exc.reason)) from exc
        except (OSError, HTTPException) as exc:
            raise QuantBenchError(str(exc)) from exc

    def _json(self, method, path, payload=None, *, timeout=None):
        with self._request(method, path, payload, timeout=timeout) as response:
            try:
                return json.load(response)
            except ValueError as exc:
                raise QuantBenchError(f"invalid JSON response for {method} {path}", response.status) from exc

    def workspace_info(self) -> dict:
        return self._json("GET", "/api/v1/workspace")

    def sources(self) -> list[dict]:
        return self._json("GET", "/api/v1/sources")

    def universes(self) -> list[dict]:
        return self._json("GET", "/api/v1/universes")

    def factors(self) -> list[dict]:
        return self._json("GET", "/api/v1/factors")

    def runs(self) -> list[dict]:
        return self._json("GET", "/api/v1/runs")

    def panel(
        self,
        source_id: str | None = None,
        universe_id: str | None = None,
        *,
        start: str | None = None,
        end: str | None = None,
        fields: list[str] | None = None,
        extra_symbols: list[str] | None = None,
        timeout: float | None = None,
    ) -> Table:
        """Read a panel as a PyArrow table, including its schema metadata."""
        import pyarrow.ipc as pa_ipc

        payload = {
            "source_id": source_id,
            "universe_id": universe_id,
            "start": start,
            "end": end,
            "fields": [] if fields is None else fields,
            "extra_symbols": [] if extra_symbols is None else extra_symbols,
        }
        with self._request("POST", "/api/v1/panel", payload, timeout=timeout) as response:
            return pa_ipc.open_stream(response).read_all()

    def bars(
        self,
        source_id: str,
        symbols: Sequence[str],
        *,
        start: str,
        end: str,
        fields: Sequence[str] | None = None,
        max_rows: int | None = None,
        timeout: float | None = None,
    ) -> Iterator[RecordBatch]:
        """Yield raw PyArrow record batches, including their schema metadata."""
        import pyarrow.ipc as pa_ipc

        payload = {
            "source_id": source_id,
            "symbols": list(symbols),
            "start": start,
            "end": end,
            "fields": [] if fields is None else list(fields),
        }
        if max_rows is not None:
            payload["max_rows"] = max_rows
        with self._request("POST", "/api/v1/bars", payload, timeout=timeout) as response:
            with pa_ipc.open_stream(response) as batches:
                yield from batches

    def save_factor(
        self,
        factor_id: str,
        table,
        *,
        name: str | None = None,
        description: str = "",
        category: str = "custom",
        tags: list[str] | None = None,
        created_by: str = "python",
        date_col: str = "date",
        symbol_col: str = "symbol",
        value_col: str = "value",
        artifact_dir: str | Path | None = None,
    ) -> dict:
        """Write a Parquet artifact and register it with the engine."""
        if not re.fullmatch(r"[A-Za-z0-9_.-]+", factor_id) or factor_id.startswith(".") or ".." in factor_id:
            raise ValueError("invalid factor_id")
        if artifact_dir is None:
            if self.workspace is None:
                raise ValueError("artifact_dir is required when connecting by URL")
            directory = self.workspace / "artifacts"
        else:
            directory = Path(artifact_dir)

        import pyarrow.parquet as pq

        directory = directory.resolve()
        directory.mkdir(parents=True, exist_ok=True)
        path = directory / f"{factor_id}.parquet"
        if hasattr(table, "to_arrow"):
            table = table.to_arrow()
        with NamedTemporaryFile(dir=directory, suffix=".parquet", delete=False) as temporary:
            temporary_path = Path(temporary.name)
        backup_path = None
        try:
            pq.write_table(table, temporary_path)
            if os.path.lexists(path):
                backup_path = path.with_name(f".{path.name}.bak-{uuid4().hex}")
                try:
                    os.link(path, backup_path, follow_symlinks=False)
                except OSError:
                    shutil.copy2(path, backup_path, follow_symlinks=False)
            temporary_path.replace(path)
        except OSError:
            if backup_path is not None:
                backup_path.unlink(missing_ok=True)
            raise
        finally:
            temporary_path.unlink(missing_ok=True)

        artifact = path
        if self.workspace is not None and path.is_relative_to(self.workspace):
            artifact = path.relative_to(self.workspace)
        payload = {
            "id": factor_id,
            "name": factor_id if name is None else name,
            "description": description,
            "category": category,
            "tags": [] if tags is None else tags,
            "created_by": created_by,
            "source": {
                "type": "artifact",
                "path": artifact.as_posix(),
                "date_col": date_col,
                "symbol_col": symbol_col,
                "value_col": value_col,
            },
        }
        try:
            registered = self._json("POST", "/api/v1/factors", payload)
        except QuantBenchError as exc:
            if exc.status_code is None:
                # The engine may have committed the registration before the connection failed.
                if backup_path is not None:
                    raise QuantBenchError(
                        f"{exc.message}; previous artifact backup is at {backup_path}"
                    ) from exc
                raise
            try:
                if backup_path is not None:
                    backup_path.replace(path)
                else:
                    path.unlink(missing_ok=True)
            except OSError as rollback_error:
                exc.add_note(f"Could not roll back {path}: {rollback_error}")
                if backup_path is not None:
                    exc.add_note(f"Previous artifact backup is at {backup_path}")
            raise

        if backup_path is not None:
            with suppress(OSError):
                backup_path.unlink(missing_ok=True)
        return registered

    def save_predictions(
        self, table, *, date_col="date", symbol_col="symbol", score_col="score",
        factor_id=None, id_prefix="ml", name=None, description="", category="ml",
        tags=None, created_by="python", max_missing_ratio=0.5, backtest=None,
    ) -> dict:
        """Canonicalize predictions, register a factor and optionally run a backtest."""
        from copy import deepcopy
        from .ml import prepare_predictions

        if not isinstance(id_prefix, str) or not re.fullmatch(r"[a-z][a-z0-9_]{0,31}", id_prefix):
            raise ValueError("invalid id_prefix")
        if backtest is not None and not isinstance(backtest, dict):
            raise ValueError("backtest must be a dict")
        canonical, digest, dates, symbols, warnings = prepare_predictions(
            table, date_col, symbol_col, score_col, max_missing_ratio
        )
        factor_id = factor_id if factor_id is not None else f"{id_prefix}_{digest[:12]}"
        factor = self.save_factor(factor_id, canonical, name=name, description=description,
                                  category=category, tags=tags, created_by=created_by)
        run = None
        if backtest is not None:
            def replace(value):
                if isinstance(value, str):
                    return factor_id if value == "$factor_id" else value
                if isinstance(value, dict):
                    return {key: replace(item) for key, item in value.items()}
                if isinstance(value, list):
                    return [replace(item) for item in value]
                return value
            try:
                run = self.run_backtest(replace(deepcopy(backtest)))
            except Exception as exc:
                exc.factor_id = factor_id
                raise
        return {"factor": factor, "factor_id": factor_id, "content_sha256": digest,
                "rows": canonical.num_rows, "dates": dates, "symbols": symbols,
                "warnings": warnings, "run": run}

    def run_backtest(self, request: dict, *, timeout=600) -> dict:
        """Submit an engine backtest request unchanged."""
        return self._json("POST", "/api/v1/runs", request, timeout=timeout)

    def save_run(self, name: str, payload: dict | None = None, **kwargs) -> dict:
        """Import a run using the engine's weights or equity request format."""
        body = {**(payload or {}), **kwargs, "name": name}
        for kind in ("weights", "equity"):
            options = body.get(kind)
            if isinstance(options, dict) and "path" in options:
                path = Path(options["path"])
                if not path.is_absolute() and path.exists():
                    path = path.resolve()
                body[kind] = {**options, "path": str(path)}
        return self._json("POST", "/api/v1/runs/import", body)
