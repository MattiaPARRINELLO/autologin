"""Tests du collecteur de statistiques (stdlib)."""

from __future__ import annotations

import base64
import json
import sys
import tempfile
import threading
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from collector import (
    COMMAND_MAX_DELIVERIES,
    COMMAND_REDELIVERY,
    MAX_AGENT_WAIT,
    RateLimiter,
    Store,
    _bounded_wait,
    make_server,
)

KEY = "cle-de-test"
SUMMARY_EVENTS = [
    ("a" * 32, "install", "0.6.2", "linux"),
    ("b" * 32, "install", "0.6.2", "windows"),
    ("c" * 32, "install", "0.6.1", "windows"),
    ("a" * 32, "signature", "0.6.2", "linux"),
    ("a" * 32, "signature", "0.6.2", "linux"),
    ("b" * 32, "signature", "0.6.2", "windows"),
]
COMMAND_TIME = 1_700_000_000


def signed_command(**overrides) -> dict:
    payload = {
        "install": "a" * 32,
        "id": "b" * 32,
        "action": "logs",
        "issuedAt": COMMAND_TIME,
        "expiresAt": COMMAND_TIME + 3600,
        "nonce": "c" * 32,
        "signature": "d" * 6618,
    }
    payload.update(overrides)
    return payload


class StoreTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.store = Store(Path(self.tmp.name) / "stats.sqlite3")

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_install_is_deduplicated(self) -> None:
        self.assertTrue(self.store.record("a" * 32, "install", "0.6.2", "linux"))
        self.assertFalse(self.store.record("a" * 32, "install", "0.6.2", "linux"))
        self.assertTrue(
            self.store.record("b" * 32, "install", "0.6.2", "linux", day="2026-01-02")
        )

    def test_signatures_are_all_counted(self) -> None:
        for _ in range(3):
            self.assertTrue(self.store.record("a" * 32, "signature", "0.6.2", "linux"))
        summary = self.store.summary()
        self.assertEqual(summary["totals"]["signatures"], 3)

    def _record_all(self, events: list[tuple[str, str, str, str]]) -> None:
        for install, name, version, os_name in events:
            self.store.record(install, name, version, os_name)

    def test_summary_counts_unique_users(self) -> None:
        self._record_all(SUMMARY_EVENTS)
        summary = self.store.summary()
        self._assert_summary(summary)

    def _assert_summary(self, summary: dict) -> None:
        totals = summary["totals"]
        self.assertEqual(totals["installs"], 3)
        self.assertEqual(totals["signers"], 2)
        self.assertEqual(totals["signatures"], 3)
        self.assertEqual(len(summary["series"]), 30)
        self.assertEqual(summary["versions"][0]["installs"], 2)
        self.assertEqual(summary["platforms"][0]["installs"], 2)

    def test_devices_keep_the_last_identity(self) -> None:
        self.store.record(
            "a" * 32, "install", "1.0.3", "windows", "PC-DE-MATTIA", "mattia"
        )
        self.store.record("a" * 32, "signature", "1.0.3", "windows")
        devices = self.store.devices()
        self.assertEqual(len(devices), 1)
        self.assertEqual(devices[0]["host"], "PC-DE-MATTIA")
        self.assertEqual(devices[0]["cesar"], "mattia")

    def test_devices_keep_the_last_health(self) -> None:
        self.store.record("a" * 32, "install", "1.1.3", "windows", health="ok")
        self.store.record("a" * 32, "health", "1.1.3", "windows", health="password")
        self.store.record("a" * 32, "signature", "1.1.3", "windows")
        devices = self.store.devices()
        self.assertEqual(devices[0]["health"], "password")

    def test_checkin_identifie_sans_compter(self) -> None:
        self.store.record(
            "a" * 32, "checkin", "1.1.1", "windows", "PC-DE-MATTIA", "mattia"
        )
        totals = self.store.summary()["totals"]
        self.assertEqual(totals["installs"], 0)
        self.assertEqual(totals["signatures"], 0)
        devices = self.store.devices()
        self.assertEqual(devices[0]["host"], "PC-DE-MATTIA")
        self.assertEqual(devices[0]["version"], "1.1.1")

    def test_old_devices_are_hidden(self) -> None:
        self.store.record("a" * 32, "install", "1.2.0", "windows")
        with self.store._connect() as connection:
            connection.execute(
                "UPDATE events SET created_at = ?",
                ("2000-01-01T00:00:00+00:00",),
            )
        self.assertEqual(self.store.devices(), [])

    def test_recent_poll_keeps_a_device_visible(self) -> None:
        self.store.record("a" * 32, "install", "1.2.0", "windows")
        with self.store._connect() as connection:
            connection.execute(
                "UPDATE events SET created_at = ?",
                ("2000-01-01T00:00:00+00:00",),
            )
        self.store.touch_device("a" * 32)
        devices = self.store.devices()
        self.assertEqual(len(devices), 1)
        self.assertNotEqual(devices[0]["seen_at"], "2000-01-01T00:00:00+00:00")

    def test_empty_summary(self) -> None:
        totals = self.store.summary()["totals"]
        self.assertEqual(totals["installs"], 0)
        self.assertEqual(totals["signatures"], 0)

    def test_messages_are_stored_newest_first(self) -> None:
        first = self.store.add_message("Titre", "Coucou")
        self.store.add_message("Autre", "Salut")
        self.assertEqual(first["title"], "Titre")
        titles = [message["title"] for message in self.store.messages()]
        self.assertEqual(titles, ["Autre", "Titre"])
        self.assertTrue(self.store.delete_message(first["id"]))
        self.assertFalse(self.store.delete_message(first["id"]))

    def test_commands_are_unique(self) -> None:
        self.assertTrue(self.store.add_command(signed_command()))
        self.assertFalse(self.store.add_command(signed_command()))

    def test_enqueue_wakes_the_long_poll(self) -> None:
        event = self.store.waiter("a" * 32)
        self.assertFalse(event.is_set())
        self.store.add_command(signed_command())
        self.assertTrue(event.is_set())
        self.assertFalse(self.store.waiter("e" * 32).is_set())

    def test_command_params_are_delivered(self) -> None:
        self.store.add_command(signed_command(action="debug", params={"minutes": 15}))
        delivered = self.store.deliver_commands("a" * 32, COMMAND_TIME + 10)
        self.assertEqual(delivered[0]["params"], {"minutes": 15})

    def test_delivery_happens_once(self) -> None:
        self.store.add_command(signed_command())
        later = COMMAND_TIME + 10
        delivered = self.store.deliver_commands("a" * 32, later)
        self.assertEqual([command["action"] for command in delivered], ["logs"])
        self.assertEqual(self.store.deliver_commands("a" * 32, later), [])
        self.assertEqual(self.store.deliver_commands("e" * 32, later), [])

    def test_expired_command_is_not_delivered(self) -> None:
        self.store.add_command(signed_command())
        self.assertEqual(self.store.deliver_commands("a" * 32, COMMAND_TIME + 7200), [])

    def test_command_without_result_is_delivered_again(self) -> None:
        self.store.add_command(signed_command())
        later = COMMAND_TIME + 10
        self.assertEqual(len(self.store.deliver_commands("a" * 32, later)), 1)
        self.assertEqual(self.store.deliver_commands("a" * 32, later), [])
        retry = later + COMMAND_REDELIVERY + 1
        self.assertEqual(len(self.store.deliver_commands("a" * 32, retry)), 1)
        self.store.record_result("a" * 32, "b" * 32, "ok", "")
        self.assertEqual(
            self.store.deliver_commands("a" * 32, retry + COMMAND_REDELIVERY + 1), []
        )

    def test_lost_response_leaves_the_command_to_deliver(self) -> None:
        self.store.add_command(signed_command())
        delivered = self.store.deliver_commands("a" * 32, COMMAND_TIME + 10)
        released = self.store.release_commands(
            "a" * 32, [command["id"] for command in delivered]
        )
        self.assertEqual(released, 1)
        again = self.store.deliver_commands("a" * 32, COMMAND_TIME + 11)
        self.assertEqual(len(again), 1)

    def test_redelivery_stops_after_a_few_attempts(self) -> None:
        self.store.add_command(signed_command())
        now = COMMAND_TIME + 10
        for _ in range(COMMAND_MAX_DELIVERIES):
            self.assertEqual(len(self.store.deliver_commands("a" * 32, now)), 1)
            now += COMMAND_REDELIVERY + 1
        self.assertEqual(self.store.deliver_commands("a" * 32, now), [])
        command = self.store.commands()[0]
        self.assertEqual(command["status"], "error")
        self.assertEqual(command["detail"], "sans resultat")

    def test_polling_purges_old_commands(self) -> None:
        self.store.add_command(signed_command())
        with self.store._connect() as connection:
            connection.execute(
                "UPDATE commands SET created_at = ?", ("2000-01-01T00:00:00+00:00",)
            )
        self.store.deliver_commands("a" * 32, COMMAND_TIME + 10)
        self.assertEqual(self.store._rows("SELECT id FROM commands"), [])

    def test_result_is_scoped_to_the_installation(self) -> None:
        self.store.add_command(signed_command())
        self.assertFalse(self.store.record_result("e" * 32, "b" * 32, "ok", ""))
        self.assertTrue(self.store.record_result("a" * 32, "b" * 32, "ok", "fini"))
        command = self.store.commands()[0]
        self.assertEqual(command["status"], "ok")
        self.assertEqual(command["detail"], "fini")

    def test_old_commands_are_purged(self) -> None:
        self.store.add_command(signed_command())
        with self.store._connect() as connection:
            connection.execute(
                "UPDATE commands SET created_at = ?", ("2000-01-01T00:00:00+00:00",)
            )
        self.assertEqual(self.store.purge_commands(), 1)
        self.assertEqual(self.store.commands(), [])


class RateLimiterTests(unittest.TestCase):
    def test_keys_are_bounded(self) -> None:
        limiter = RateLimiter(limit=5, window=3600, max_keys=10)
        for index in range(100):
            self.assertTrue(limiter.allow(f"install:{index:032x}"))
        self.assertLessEqual(len(limiter._hits), 10)

    def test_expired_keys_are_dropped_before_eviction(self) -> None:
        limiter = RateLimiter(limit=1, window=60, max_keys=2)
        self.assertTrue(limiter.allow("ancienne"))
        with limiter._lock:
            for hits in limiter._hits.values():
                hits[0] -= 3600
        self.assertTrue(limiter.allow("recente"))
        self.assertTrue(limiter.allow("autre"))
        self.assertNotIn("ancienne", limiter._hits)
        self.assertIn("recente", limiter._hits)

    def test_limit_still_applies(self) -> None:
        limiter = RateLimiter(limit=2, window=3600, max_keys=10)
        self.assertTrue(limiter.allow("a"))
        self.assertTrue(limiter.allow("a"))
        self.assertFalse(limiter.allow("a"))


class HttpTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.store = Store(Path(self.tmp.name) / "stats.sqlite3")
        self._start_http()

    def _start_http(self) -> None:
        options = {
            "ingest_key": KEY,
            "dashboard_password": "secret",
            "log_dir": Path(self.tmp.name) / "logs",
        }
        self.server = make_server(0, self.store, **options)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        port = self.server.server_address[1]
        self.base = f"http://127.0.0.1:{port}"

    def tearDown(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)
        self.tmp.cleanup()

    def _post_request(self, payload: dict, key: str) -> urllib.request.Request:
        headers = {"Content-Type": "application/json", "X-CheckMate-Key": key}
        body = json.dumps(payload).encode("utf-8")
        return urllib.request.Request(
            self.base + "/api/event", data=body, headers=headers, method="POST"
        )

    def post(self, payload: dict, key: str = KEY) -> tuple[int, dict]:
        try:
            with urllib.request.urlopen(self._post_request(payload, key)) as response:
                return response.status, json.loads(response.read())
        except urllib.error.HTTPError as error:
            return error.code, json.loads(error.read() or b"{}")

    def event(self, **overrides) -> dict:
        payload = {
            "install": "a" * 32,
            "event": "install",
            "version": "0.6.2",
            "os": "linux",
        }
        payload.update(overrides)
        return payload

    def test_valid_event_is_accepted_once(self) -> None:
        status, body = self.post(self.event())
        self.assertEqual(status, 202)
        self.assertFalse(body["duplicate"])

        status, body = self.post(self.event())
        self.assertEqual(status, 202)
        self.assertTrue(body["duplicate"])

    def test_checkin_event_is_accepted(self) -> None:
        status, body = self.post(self.event(event="checkin"))
        self.assertEqual(status, 202)
        self.assertFalse(body["duplicate"])
        self.assertEqual(self.store.summary()["totals"]["installs"], 0)

    def test_bad_key_is_rejected(self) -> None:
        status, _ = self.post(self.event(), key="faux")
        self.assertEqual(status, 401)

    def test_bad_payload_is_rejected(self) -> None:
        for payload in (
            self.event(event="daily"),
            self.event(event="inconnu"),
            self.event(install="pas-un-hex"),
            self.event(version=""),
            self.event(os="beos"),
        ):
            status, _ = self.post(payload)
            self.assertEqual(status, 400, payload)

    def _authorized_request(self, path: str) -> urllib.request.Request:
        return urllib.request.Request(self.base + path, headers=self._auth_headers())

    def _auth_headers(self) -> dict[str, str]:
        token = base64.b64encode(b"checkmate:secret").decode("ascii")
        return {"Authorization": f"Basic {token}"}

    def test_dashboard_requires_password(self) -> None:
        with urllib.request.urlopen(self.base + "/health") as response:
            self.assertEqual(response.status, 200)
        self._assert_unauthorized("/")
        with urllib.request.urlopen(self._authorized_request("/")) as response:
            self.assertIn("CheckMate", response.read().decode("utf-8"))

    def _assert_unauthorized(self, path: str) -> None:
        with self.assertRaises(urllib.error.HTTPError) as raised:
            urllib.request.urlopen(self.base + path)
        self.assertEqual(raised.exception.code, 401)

    def test_devices_endpoint_is_authenticated(self) -> None:
        self.post(self.event(host="PC-DE-MATTIA", cesar="mattia"))
        self._assert_unauthorized("/api/devices")
        with urllib.request.urlopen(
            self._authorized_request("/api/devices")
        ) as response:
            data = json.loads(response.read())
        self.assertEqual(data["devices"][0]["host"], "PC-DE-MATTIA")
        self.assertEqual(data["devices"][0]["cesar"], "mattia")

    def test_health_event_is_accepted(self) -> None:
        status, _ = self.post(self.event(event="health", health="password"))
        self.assertEqual(status, 202)
        self.assertEqual(self.store.devices()[0]["health"], "password")

    def test_bad_health_is_dropped(self) -> None:
        self.post(self.event(health="<script>"))
        self.assertIsNone(self.store.devices()[0]["health"])

    def test_bad_identity_is_dropped(self) -> None:
        self.post(self.event(host="<script>"))
        devices = self.store.devices()
        self.assertIsNone(devices[0]["host"])

    def test_stats_endpoint(self) -> None:
        self.post(self.event())
        token = base64.b64encode(b"checkmate:secret").decode("ascii")
        request = urllib.request.Request(
            self.base + "/api/stats", headers={"Authorization": f"Basic {token}"}
        )
        with urllib.request.urlopen(request) as response:
            data = json.loads(response.read())
        self.assertEqual(data["totals"]["installs"], 1)

    def _broadcast_request(self, payload: dict, *, authorized: bool):
        headers = {"Content-Type": "application/json"}
        if authorized:
            headers.update(self._auth_headers())
        body = json.dumps(payload).encode("utf-8")
        return urllib.request.Request(
            self.base + "/api/messages", data=body, headers=headers, method="POST"
        )

    def broadcast(self, payload: dict, *, authorized: bool = True):
        request = self._broadcast_request(payload, authorized=authorized)
        try:
            with urllib.request.urlopen(request) as response:
                return response.status, json.loads(response.read())
        except urllib.error.HTTPError as error:
            return error.code, json.loads(error.read() or b"{}")

    def test_messages_endpoint_is_public(self) -> None:
        self.store.add_message("Titre", "Coucou")
        with urllib.request.urlopen(self.base + "/api/messages") as response:
            data = json.loads(response.read())
        self.assertEqual(data["messages"][0]["message"], "Coucou")

    def test_sending_message_requires_password(self) -> None:
        status, _ = self.broadcast(
            {"title": "Titre", "message": "Coucou"}, authorized=False
        )
        self.assertEqual(status, 401)

    def test_message_is_created_and_deleted(self) -> None:
        status, body = self.broadcast({"title": "Titre", "message": "Coucou"})
        self.assertEqual(status, 201)
        delete = urllib.request.Request(
            self.base + f"/api/messages?id={body['id']}",
            headers=self._auth_headers(),
            method="DELETE",
        )
        with urllib.request.urlopen(delete) as response:
            self.assertEqual(response.status, 200)
        self.assertEqual(self.store.messages(), [])

    def test_bad_message_is_rejected(self) -> None:
        payloads = (
            {"title": "", "message": "Coucou"},
            {"title": "Titre", "message": ""},
            {"title": "x" * 81, "message": "Coucou"},
            {"title": "Titre", "message": "x" * 401},
        )
        for payload in payloads:
            status, _ = self.broadcast(payload)
            self.assertEqual(status, 400, payload)

    def _agent_post(self, path: str, data: bytes, headers: dict[str, str]):
        request = urllib.request.Request(
            self.base + path, data=data, headers=headers, method="POST"
        )
        try:
            with urllib.request.urlopen(request) as response:
                return response.status, json.loads(response.read() or b"{}")
        except urllib.error.HTTPError as error:
            return error.code, json.loads(error.read() or b"{}")

    def enqueue(self, payload: dict, *, authorized: bool = True):
        headers = {"Content-Type": "application/json"}
        if authorized:
            headers.update(self._auth_headers())
        return self._agent_post(
            "/api/agent/commands", json.dumps(payload).encode("utf-8"), headers
        )

    def commands(self, install: str = "a" * 32):
        url = self.base + f"/api/agent/commands?install={install}&version=1.0.3"
        try:
            with urllib.request.urlopen(url) as response:
                return response.status, json.loads(response.read())
        except urllib.error.HTTPError as error:
            return error.code, json.loads(error.read() or b"{}")

    def test_wait_is_bounded(self) -> None:
        self.assertEqual(_bounded_wait("999"), MAX_AGENT_WAIT)
        self.assertEqual(_bounded_wait("-5"), 0.0)
        self.assertEqual(_bounded_wait("pas un nombre"), 0.0)
        self.assertEqual(_bounded_wait("12"), 12.0)

    def test_enqueue_requires_password(self) -> None:
        status, _ = self.enqueue(signed_command(), authorized=False)
        self.assertEqual(status, 401)
        self.assertEqual(self.store.commands(), [])

    def test_enqueue_and_validate_command(self) -> None:
        status, body = self.enqueue(signed_command())
        self.assertEqual(status, 201)
        self.assertEqual(body["id"], "b" * 32)
        status, _ = self.enqueue(signed_command())
        self.assertEqual(status, 409)

    def test_command_params_are_kept(self) -> None:
        payload = signed_command(action="debug", params={"minutes": 15})
        status, _ = self.enqueue(payload)
        self.assertEqual(status, 201)
        self.assertEqual(self.store.commands()[0]["params"], {"minutes": 15})

    def test_bad_command_is_rejected(self) -> None:
        payloads = (
            signed_command(install="pas-un-hex"),
            signed_command(action="shell"),
            signed_command(id="court"),
            signed_command(issuedAt="1700000000"),
            signed_command(expiresAt=COMMAND_TIME + 24 * 3600 + 1),
            signed_command(nonce="pas-un-hex"),
            signed_command(signature="d" * 64),
            signed_command(params="pas un objet"),
            signed_command(params={"x": "y" * 4096}),
        )
        for payload in payloads:
            status, _ = self.enqueue(payload)
            self.assertEqual(status, 400, payload)
        self.assertEqual(self.store.commands(), [])

    def test_command_is_delivered_once(self) -> None:
        issued_at = int(time.time())
        self.enqueue(signed_command(issuedAt=issued_at, expiresAt=issued_at + 3600))
        install = "a" * 32
        status, body = self.commands(install)
        self.assertEqual(status, 200)
        self.assertEqual(len(body["commands"]), 1)
        command = body["commands"][0]
        self.assertEqual(command["action"], "logs")
        self.assertEqual(command["nonce"], "c" * 32)
        self.assertEqual(command["signature"], "d" * 6618)
        self.assertEqual(self.commands(install)[1]["commands"], [])
        self.assertEqual(self.commands("e" * 32)[1]["commands"], [])

    def test_expired_command_is_not_delivered(self) -> None:
        issued_at = int(time.time()) - 7200
        self.enqueue(signed_command(issuedAt=issued_at, expiresAt=issued_at + 3600))
        self.assertEqual(self.commands()[1]["commands"], [])

    def test_polling_quota_is_per_installation(self) -> None:
        for _ in range(130):
            status, _ = self.commands("a" * 32)
            self.assertEqual(status, 200)
        self.assertEqual(self.commands("e" * 32)[0], 200)

    def result(self, payload: dict):
        headers = {"Content-Type": "application/json"}
        return self._agent_post(
            "/api/agent/result", json.dumps(payload).encode("utf-8"), headers
        )

    def test_result_updates_the_command(self) -> None:
        self.enqueue(signed_command())
        payload = {"install": "a" * 32, "id": "b" * 32, "status": "ok"}
        status, _ = self.result({**payload, "install": "e" * 32})
        self.assertEqual(status, 404)
        status, _ = self.result({**payload, "status": "peut-etre"})
        self.assertEqual(status, 400)
        status, _ = self.result({**payload, "detail": "archive prete"})
        self.assertEqual(status, 200)
        command = self.store.commands()[0]
        self.assertEqual(command["status"], "ok")
        self.assertEqual(command["detail"], "archive prete")

    def upload(self, body: bytes, *, command_id: str = "b" * 32, install="a" * 32):
        headers = {"Content-Type": "application/octet-stream"}
        path = f"/api/agent/logs?install={install}&id={command_id}"
        return self._agent_post(path, body, headers)

    def test_log_storage_failure_is_reported(self) -> None:
        self.enqueue(signed_command())
        blocker = Path(self.tmp.name) / "pas-un-dossier"
        blocker.write_text("x", encoding="utf-8")
        self.server.RequestHandlerClass.log_dir = blocker
        status, body = self.upload(b"journal")
        self.assertEqual(status, 500)
        self.assertEqual(body["error"], "log_storage_unavailable")

    def test_log_upload_is_bounded_and_downloadable(self) -> None:
        self.enqueue(signed_command())
        status, _ = self.upload(b"journal", install="e" * 32)
        self.assertEqual(status, 404)
        status, _ = self.upload(b"journal")
        self.assertEqual(status, 201)
        path = Path(self.tmp.name) / "logs" / f"{'b' * 32}-{'a' * 32}.bin"
        self.assertEqual(path.read_bytes(), b"journal")
        self.assertTrue(self.store.commands()[0]["has_log"])
        request = self._authorized_request(
            f"/api/commands/log?install={'a' * 32}&id={'b' * 32}"
        )
        with urllib.request.urlopen(request) as response:
            self.assertEqual(response.read(), b"journal")

    def test_oversized_log_is_rejected(self) -> None:
        self.enqueue(signed_command())
        status, body = self.upload(b"x" * (10 * 1024 * 1024 + 1))
        self.assertEqual(status, 413)
        self.assertEqual(body["error"], "too_large")
        self.assertFalse(self.store.commands()[0]["has_log"])


if __name__ == "__main__":
    unittest.main()
