#!/usr/bin/python3
"""Loopback-only, fake-only provider gateway for the isolated dev/e2e stack."""

import hmac
import json
import os
import re
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import unquote

MODEL_RE = re.compile(r"^[A-Za-z0-9._:-]{1,128}$")


class Admin(BaseHTTPRequestHandler):
    """Implement the gateway's credentials scope without any upstream requests."""

    states = {}

    def log_message(self, *_args):
        """Keep auth headers, device codes and session metadata out of logs."""

    def reply(self, status, body=None):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        if body is not None:
            self.wfile.write(json.dumps(body).encode())

    def handle_admin(self):
        if not hmac.compare_digest(
            self.headers.get("Authorization", ""),
            "Bearer " + os.environ["SR_GATEWAY_CREDENTIALS_TOKEN"],
        ):
            self.reply(403)
            return
        parts = self.path.split("/")
        if len(parts) not in (4, 5) or parts[1:3] != ["admin", "credentials"]:
            self.reply(404)
            return
        user = unquote(parts[3])
        linking = len(parts) == 5 and parts[4] == "link"
        personal = len(parts) == 5 and parts[4] == "sub2api"
        testing = len(parts) == 5 and parts[4] == "test"
        if len(parts) == 5 and not linking and not personal and not testing:
            self.reply(404)
            return
        status = self.states.setdefault(user, {
            "mode": "chatgpt_plan", "state": "relink_needed", "relink_reason": "terminal",
            "label": None, "plan": None, "paused_until": None, "last_call": None,
        })
        length = int(self.headers.get("Content-Length", "0"))
        if length > 16384:
            self.reply(413)
            return
        body = json.loads(self.rfile.read(length)) if length else None
        generation = status.get("telemetry", {}).get("link_generation", 0)
        if personal:
            if self.command != "PUT" or not isinstance(body, dict) or body.get("api_key") != "sk-fake-only":
                self.reply(400)
                return
            if body.get("link_generation") != generation:
                self.reply(409)
                return
            status.update(mode="sub2api", state="linked", relink_reason=None, label=None, plan=None,
                          last_call=None, telemetry={"link_generation": generation + 1})
            self.reply(204)
        elif testing:
            if (
                self.command != "POST"
                or not isinstance(body, dict)
                or set(body.keys()) != {"model"}
                or not isinstance(body.get("model"), str)
                or not MODEL_RE.match(body["model"])
            ):
                self.reply(400)
                return
            if status["state"] != "linked":
                self.reply(403, {"error": {"code": "credential_unlinked"}})
                return
            at = datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")
            call_status = {"state": "working"}
            status["last_call"] = {"at": at, "status": call_status}
            self.reply(200, {
                "at": at,
                "mode": status["mode"],
                "model": body["model"],
                "duration_ms": 1,
                "status": call_status,
            })
        elif self.command == "POST" and linking:
            if body != {"mode": "chatgpt_plan"}:
                self.reply(400)
                return
            status.update(state="linking", relink_reason=None)
            self.reply(200, {"user_code": "FAKE-PLAN", "verification_url": "http://127.0.0.1/fake-device",
                             "expires_at": (datetime.now(timezone.utc) + timedelta(minutes=5)).isoformat()})
        elif self.command == "GET":
            if linking and status["state"] == "linking":
                status.update(mode="chatgpt_plan", state="linked", label="Fake payer", plan="fake",
                              last_call=None, telemetry={"link_generation": generation + 1})
            self.reply(200, status)
        elif self.command == "DELETE" and not linking and isinstance(body, dict) and body.get("user") == user:
            if body.get("link_generation", generation if status["mode"] == "chatgpt_plan" else None) != generation:
                self.reply(409)
                return
            status.update(mode="chatgpt_plan", state="relink_needed", relink_reason="terminal",
                          label=None, plan=None, last_call=None, telemetry={"link_generation": generation + 1})
            self.reply(204)
        else:
            self.reply(400)

    do_GET = handle_admin
    do_POST = handle_admin
    do_PUT = handle_admin
    do_DELETE = handle_admin


if __name__ == "__main__":
    print("fake gateway admin listening on loopback", flush=True)
    HTTPServer(("127.0.0.1", int(os.environ["SR_FAKE_GATEWAY_PORT"])), Admin).serve_forever()
