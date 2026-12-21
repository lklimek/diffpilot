"""Tests for the loopback-only dev fake gateway admin endpoint."""

import importlib.util
import json
import os
import threading
import urllib.error
import urllib.request
from http.server import HTTPServer
from pathlib import Path

FAKE_GATEWAY = Path(__file__).resolve().parents[2] / "deploy" / "dev" / "fake-gateway.py"


def _load_fake_gateway():
    spec = importlib.util.spec_from_file_location("fake_gateway", FAKE_GATEWAY)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def _request(base, method, path, token, body=None):
    data = json.dumps(body).encode() if body is not None else None
    headers = {"Authorization": f"Bearer {token}"}
    if data is not None:
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(base + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            raw = resp.read()
            return resp.status, json.loads(raw) if raw else None
    except urllib.error.HTTPError as exc:
        raw = exc.read()
        return exc.code, json.loads(raw) if raw else None


def test_fake_gateway_test_llm_lifecycle(monkeypatch):
    mod = _load_fake_gateway()
    mod.Admin.states = {}
    token = "fake-dev-scope-token-0123456789abcdef"
    monkeypatch.setenv("SR_GATEWAY_CREDENTIALS_TOKEN", token)
    server = HTTPServer(("127.0.0.1", 0), mod.Admin)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    base = f"http://127.0.0.1:{server.server_address[1]}"
    try:
        # Wrong bearer scope is forbidden.
        status, _ = _request(base, "POST", "/admin/credentials/alice/test", "wrong", {"model": "gpt-6.1-sol"})
        assert status == 403

        # Unlinked payer gets 403 credential_unlinked.
        status, body = _request(base, "POST", "/admin/credentials/alice/test", token, {"model": "gpt-6.1-sol"})
        assert status == 403
        assert body == {"error": {"code": "credential_unlinked"}}

        # Invalid body or extra fields get 400.
        status, _ = _request(base, "POST", "/admin/credentials/alice/test", token, {"model": "bad model!"})
        assert status == 400
        status, _ = _request(
            base,
            "POST",
            "/admin/credentials/alice/test",
            token,
            {"model": "gpt-6.1-sol", "extra": 1},
        )
        assert status == 400

        # Link via manual provider, run test, verify persisted last_call.
        status, _ = _request(
            base,
            "PUT",
            "/admin/credentials/alice/sub2api",
            token,
            {"api_key": "sk-fake-only", "link_generation": 0},
        )
        assert status == 204
        status, result = _request(base, "POST", "/admin/credentials/alice/test", token, {"model": "gpt-6.2-sol"})
        assert status == 200
        assert result["mode"] == "sub2api"
        assert result["model"] == "gpt-6.2-sol"
        assert result["status"] == {"state": "working"}
        assert result["at"].endswith("Z")

        status, cred = _request(base, "GET", "/admin/credentials/alice", token)
        assert status == 200
        assert cred["last_call"] == {"at": result["at"], "status": {"state": "working"}}

        # Unlink clears last_call and returns to 403 on test.
        status, _ = _request(
            base,
            "DELETE",
            "/admin/credentials/alice",
            token,
            {"user": "alice", "link_generation": 1},
        )
        assert status == 204
        status, cred = _request(base, "GET", "/admin/credentials/alice", token)
        assert status == 200
        assert cred["last_call"] is None
        status, _ = _request(base, "POST", "/admin/credentials/alice/test", token, {"model": "gpt-6.2-sol"})
        assert status == 403
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=5)
