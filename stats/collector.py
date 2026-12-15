"""Collecteur de statistiques CheckMate (stdlib uniquement).

Recoit deux evenements anonymes envoyes par l'application :

- ``install`` : premiere installation, une seule fois par identifiant ;
- ``signature`` : une signature reussie.

Il heberge aussi la diffusion de messages : le mainteneur publie un court
message depuis le tableau de bord, les installations le lisent via
``GET /api/messages`` et l'affichent en notification.

Il porte enfin le canal d'assistance : le mainteneur enfile une commande deja
signee depuis le tableau de bord, l'installation la retire via
``GET /api/agent/commands``, puis renvoie son resultat et, pour ``logs``, son
archive sous ``POST /api/agent/logs``.

La base SQLite ne contient ni adresse IP, ni identifiant CESAR, ni contenu de
signature. Seul un identifiant d'installation aleatoire distingue les machines.

Lancement :

    CHECKMATE_INGEST_KEY=... python collector.py

Variables d'environnement :

- ``CHECKMATE_INGEST_KEY`` : cle attendue dans l'en-tete ``X-CheckMate-Key``.
- ``CHECKMATE_STATS_DB`` : chemin du fichier SQLite (defaut ``stats.sqlite3``).
- ``CHECKMATE_DASHBOARD_PASSWORD`` : mot de passe du tableau
  de bord (optionnel).
- ``CHECKMATE_DASHBOARD_USER`` : utilisateur du tableau de bord
  (defaut ``checkmate``).
- ``CHECKMATE_AGENT_LOGS`` : dossier des journaux d'assistance
  (defaut ``data/logs``).
- ``PORT`` : port d'ecoute (defaut ``8099``).
"""

from __future__ import annotations

import hmac
import json
import logging
import os
import re
import sqlite3
import threading
import time
from collections import deque
from datetime import UTC, datetime, timedelta
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlparse

logger = logging.getLogger("checkmate-stats")

EVENTS = {"install", "signature", "checkin", "health"}
PLATFORMS = {"windows", "linux", "macos", "other"}
HEALTH = {"ok", "password", "credentials", "error"}
INSTALL_RE = re.compile(r"^[0-9a-f]{8,64}$")
VERSION_RE = re.compile(r"^[0-9A-Za-z.+-]{1,32}$")
IDENTITY_RE = re.compile(r"^[0-9A-Za-z._@\\-]{1,64}$")
EVENT_PATH = "/api/event"
MESSAGES_PATH = "/api/messages"
AGENT_COMMANDS_PATH = "/api/agent/commands"
AGENT_RESULT_PATH = "/api/agent/result"
AGENT_LOGS_PATH = "/api/agent/logs"
COMMANDS_PATH = "/api/commands"
COMMAND_LOG_PATH = "/api/commands/log"
MAX_BODY = 4096
MAX_COMMAND_BODY = 16 * 1024
MAX_MESSAGE_TITLE = 80
MAX_MESSAGE_TEXT = 400
MAX_MESSAGES = 50
RATE_WINDOW = 3600
RATE_LIMIT = 120
MAX_RATE_KEYS = 2000
AGENT_RATE_LIMIT = 600
# Plusieurs installations peuvent partager une seule IP (ecole, NAT). Le
# plafond par IP doit couvrir tout un parc sans affamer les journaux.
AGENT_IP_RATE_LIMIT = 6000
COMMAND_REDELIVERY = 600
COMMAND_MAX_DELIVERIES = 3
# Duree maximale pendant laquelle une interrogation reste ouverte.
MAX_AGENT_WAIT = 50
# Relecture de securite quand aucune commande n'a reveille l'attente.
AGENT_WAIT_STEP = 5.0
COMMAND_NO_RESULT = "sans resultat"
COMMAND_PURGE_INTERVAL = 3600
COMMAND_ACTIONS = {
    "logs",
    "update",
    "restart",
    "diagnostic",
    "probe",
    "selectors",
    "session",
    "autostart",
    "debug",
    "browser",
}
COMMAND_STATUSES = {"ok", "error"}
MAX_COMMAND_PARAMS = 2048
COMMAND_ID_RE = re.compile(r"^[0-9a-f]{8,64}$")
NONCE_RE = re.compile(r"^[0-9a-f]{16,128}$")
SIGNATURE_RE = re.compile(r"^[0-9a-f]{128,16384}$")
MAX_COMMAND_LIFETIME = 24 * 3600
MAX_COMMAND_DETAIL = 1000
MAX_WAITERS = 5000
MAX_AGENT_BODY = 10 * 1024 * 1024
COMMAND_RETENTION_DAYS = 30
MAX_COMMANDS = 200
DEVICE_ACTIVE_HOURS = 24

SCHEMA = """
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    install_id TEXT NOT NULL,
    name TEXT NOT NULL,
    version TEXT NOT NULL,
    os TEXT NOT NULL,
    day TEXT NOT NULL,
    created_at TEXT NOT NULL,
    health TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS one_install
    ON events(install_id) WHERE name = 'install';
DROP INDEX IF EXISTS one_daily;
CREATE INDEX IF NOT EXISTS by_day ON events(day);
CREATE TABLE IF NOT EXISTS messages (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    title TEXT NOT NULL,
    message TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS commands (
    id TEXT PRIMARY KEY,
    install_id TEXT NOT NULL,
    action TEXT NOT NULL,
    issued_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    nonce TEXT NOT NULL,
    params TEXT,
    signature TEXT NOT NULL,
    created_at TEXT NOT NULL,
    delivered_at TEXT,
    deliveries INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'pending',
    detail TEXT,
    log_path TEXT
);
CREATE INDEX IF NOT EXISTS commands_by_install ON commands(install_id);
CREATE TABLE IF NOT EXISTS device_seen (
    install_id TEXT PRIMARY KEY,
    seen_at TEXT NOT NULL
);
"""

INSERT_EVENT = (
    "INSERT OR IGNORE INTO events "
    "(install_id, name, version, os, day, created_at, host, cesar, health) "
    "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"
)
SQL_INSTALLS = "SELECT COUNT(DISTINCT install_id) FROM events WHERE name = 'install'"
SQL_SIGNATURES = "SELECT COUNT(*) FROM events WHERE name = 'signature'"
SQL_SIGNERS = "SELECT COUNT(DISTINCT install_id) FROM events WHERE name = 'signature'"
SQL_SERIES = (
    "SELECT day, COALESCE(SUM(name = 'signature'), 0) AS signatures "
    "FROM events WHERE day >= ? GROUP BY day"
)
SQL_VERSIONS = (
    "SELECT version, COUNT(*) AS installs FROM events "
    "WHERE name = 'install' GROUP BY version "
    "ORDER BY installs DESC, version DESC"
)
SQL_PLATFORMS = (
    "SELECT os, COUNT(*) AS installs FROM events "
    "WHERE name = 'install' GROUP BY os ORDER BY installs DESC"
)
SQL_MESSAGES = (
    "SELECT id, title, message, created_at FROM messages ORDER BY id DESC LIMIT ?"
)
INSERT_MESSAGE = "INSERT INTO messages (title, message, created_at) VALUES (?, ?, ?)"
DELETE_MESSAGE = "DELETE FROM messages WHERE id = ?"
INSERT_COMMAND = (
    "INSERT OR IGNORE INTO commands "
    "(id, install_id, action, issued_at, expires_at, nonce, params, signature, created_at) "
    "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)"
)
SQL_DELIVER_COMMANDS = (
    "UPDATE commands SET delivered_at = ?, deliveries = deliveries + 1 "
    "WHERE install_id = ? AND expires_at > ? "
    "AND (delivered_at IS NULL "
    "OR (status = 'pending' AND delivered_at <= ? AND deliveries < ?)) "
    "RETURNING id, action, issued_at, expires_at, nonce, params, signature"
)
SQL_ABANDON_COMMANDS = (
    "UPDATE commands SET status = 'error', detail = ? "
    "WHERE install_id = ? AND status = 'pending' AND expires_at > ? "
    "AND delivered_at <= ? AND deliveries >= ?"
)
SQL_RELEASE_COMMANDS = (
    "UPDATE commands SET delivered_at = NULL "
    "WHERE install_id = ? AND id = ? AND status = 'pending'"
)
SQL_COMMAND_RESULT = (
    "UPDATE commands SET status = ?, detail = ? WHERE id = ? AND install_id = ?"
)
SQL_COMMAND_OWNER = "SELECT 1 FROM commands WHERE id = ? AND install_id = ?"
SQL_COMMAND_LOG = "UPDATE commands SET log_path = ? WHERE id = ? AND install_id = ?"
SQL_COMMANDS = (
    "SELECT id, install_id, action, params, status, detail, created_at, delivered_at, "
    "log_path FROM commands ORDER BY created_at DESC, rowid DESC LIMIT ?"
)
SQL_PURGE_COMMANDS = "SELECT id, log_path FROM commands WHERE created_at < ?"
DELETE_COMMAND = "DELETE FROM commands WHERE id = ?"
SQL_COMMAND_LOGS = "SELECT log_path FROM commands WHERE id = ? AND install_id = ?"
TOUCH_DEVICE = (
    "INSERT INTO device_seen (install_id, seen_at) VALUES (?, ?) "
    "ON CONFLICT(install_id) DO UPDATE SET seen_at = excluded.seen_at "
    "WHERE excluded.seen_at > device_seen.seen_at"
)


class Store:
    """Acces SQLite, une connexion par operation (serveur multi-thread)."""

    def __init__(self, path: str | Path) -> None:
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self._purge_lock = threading.Lock()
        self._next_purge = 0.0
        # Reveil des long-polls : une commande enfilee libere son attente sans
        # relire SQLite toutes les secondes.
        self._waiter_lock = threading.Lock()
        self._waiters: dict[str, threading.Event] = {}
        with self._connect() as connection:
            connection.executescript(SCHEMA)
            columns = {
                row[1]
                for row in connection.execute("PRAGMA table_info(events)").fetchall()
            }
            for column in ("host", "cesar", "health"):
                if column not in columns:
                    connection.execute(f"ALTER TABLE events ADD COLUMN {column} TEXT")
            command_columns = {
                row[1]
                for row in connection.execute("PRAGMA table_info(commands)").fetchall()
            }
            if "deliveries" not in command_columns:
                connection.execute(
                    "ALTER TABLE commands "
                    "ADD COLUMN deliveries INTEGER NOT NULL DEFAULT 0"
                )
            if "params" not in command_columns:
                connection.execute("ALTER TABLE commands ADD COLUMN params TEXT")

    def _connect(self) -> sqlite3.Connection:
        connection = sqlite3.connect(self.path, timeout=10)
        connection.execute("PRAGMA journal_mode=WAL")
        return connection

    def record(
        self,
        install_id,
        name,
        version,
        os_name,
        host=None,
        cesar=None,
        health=None,
        *,
        day=None,
    ) -> bool:
        current_day = day or datetime.now(UTC).date().isoformat()
        created_at = datetime.now(UTC).isoformat(timespec="seconds")
        values = (
            install_id,
            name,
            version,
            os_name,
            current_day,
            created_at,
            host,
            cesar,
            health,
        )
        with self._connect() as connection:
            cursor = connection.execute(INSERT_EVENT, values)
            return cursor.rowcount > 0

    def _one(self, query: str, *params) -> int:
        with self._connect() as connection:
            row = connection.execute(query, params).fetchone()
        return int(row[0] or 0) if row else 0

    def _rows(self, query: str, *params) -> list[sqlite3.Row]:
        with self._connect() as connection:
            connection.row_factory = sqlite3.Row
            return list(connection.execute(query, params))

    def _totals(self) -> dict:
        return {
            "installs": self._one(SQL_INSTALLS),
            "signatures": self._one(SQL_SIGNATURES),
            "signers": self._one(SQL_SIGNERS),
        }

    def _series(self, days: int) -> list[dict]:
        start_day = datetime.now(UTC).date() - timedelta(days=days - 1)
        rows = self._rows(SQL_SERIES, start_day.isoformat())
        found = {row["day"]: row for row in rows}
        return [self._series_point(start_day, found, offset) for offset in range(days)]

    @staticmethod
    def _series_point(start_day, found: dict, offset: int) -> dict:
        day = (start_day + timedelta(days=offset)).isoformat()
        row = found.get(day)
        signatures = int(row["signatures"]) if row else 0
        return {"day": day, "signatures": signatures}

    def _versions(self) -> list[dict]:
        rows = self._rows(SQL_VERSIONS)
        return [
            {"version": row["version"], "installs": int(row["installs"])}
            for row in rows
        ]

    def _platforms(self) -> list[dict]:
        rows = self._rows(SQL_PLATFORMS)
        return [{"os": row["os"], "installs": int(row["installs"])} for row in rows]

    def summary(self, days: int = 30) -> dict:
        return {
            "totals": self._totals(),
            "series": self._series(days),
            "versions": self._versions(),
            "platforms": self._platforms(),
            "updated_at": datetime.now(UTC).isoformat(timespec="seconds"),
        }

    def touch_device(self, install_id: str, at: str | None = None) -> None:
        """Note le dernier contact d'une installation qui interroge le canal."""
        seen_at = at or datetime.now(UTC).isoformat(timespec="seconds")
        with self._connect() as connection:
            connection.execute(TOUCH_DEVICE, (install_id, seen_at))

    def devices(self, limit: int = 200) -> list[dict]:
        """Appareils actifs, avec la derniere identite et le dernier contact vus."""
        cutoff = (datetime.now(UTC) - timedelta(hours=DEVICE_ACTIVE_HOURS)).isoformat(
            timespec="seconds"
        )
        return [
            dict(row)
            for row in self._rows(
                "SELECT e.install_id, e.version, e.os, "
                "CASE WHEN s.seen_at > e.created_at THEN s.seen_at "
                "ELSE e.created_at END AS seen_at, "
                "(SELECT h.host FROM events h WHERE h.install_id = e.install_id "
                "AND h.host IS NOT NULL ORDER BY h.id DESC LIMIT 1) AS host, "
                "(SELECT c.cesar FROM events c WHERE c.install_id = e.install_id "
                "AND c.cesar IS NOT NULL ORDER BY c.id DESC LIMIT 1) AS cesar, "
                "(SELECT h.health FROM events h WHERE h.install_id = e.install_id "
                "AND h.health IS NOT NULL ORDER BY h.id DESC LIMIT 1) AS health "
                "FROM events e "
                "LEFT JOIN device_seen s ON s.install_id = e.install_id "
                "WHERE e.id IN (SELECT MAX(id) FROM events GROUP BY install_id) "
                "AND (e.created_at >= ? OR s.seen_at >= ?) "
                "ORDER BY seen_at DESC LIMIT ?",
                cutoff,
                cutoff,
                limit,
            )
        ]

    def messages(self, limit: int = MAX_MESSAGES) -> list[dict]:
        return [dict(row) for row in self._rows(SQL_MESSAGES, limit)]

    def add_message(self, title: str, message: str) -> dict:
        created_at = datetime.now(UTC).isoformat(timespec="seconds")
        with self._connect() as connection:
            cursor = connection.execute(INSERT_MESSAGE, (title, message, created_at))
        return {
            "id": cursor.lastrowid,
            "title": title,
            "message": message,
            "created_at": created_at,
        }

    def delete_message(self, message_id: int) -> bool:
        with self._connect() as connection:
            cursor = connection.execute(DELETE_MESSAGE, (message_id,))
        return cursor.rowcount > 0

    def waiter(self, install_id: str) -> threading.Event:
        """Evenement reveille quand une commande est enfilee pour l'installation."""
        with self._waiter_lock:
            event = self._waiters.get(install_id)
            if event is not None:
                return event
            if len(self._waiters) >= MAX_WAITERS:
                for key in [k for k, v in self._waiters.items() if not v.is_set()]:
                    self._waiters.pop(key, None)
                    if len(self._waiters) < MAX_WAITERS:
                        break
            event = threading.Event()
            self._waiters[install_id] = event
            return event

    def _notify_waiter(self, install_id: str) -> None:
        with self._waiter_lock:
            event = self._waiters.get(install_id)
        if event is not None:
            event.set()

    def add_command(self, command: dict) -> bool:
        """Enfile une commande deja signee, ``False`` si son identifiant existe."""
        created_at = datetime.now(UTC).isoformat(timespec="seconds")
        params = command.get("params")
        values = (
            command["id"],
            command["install"],
            command["action"],
            command["issuedAt"],
            command["expiresAt"],
            command["nonce"],
            json.dumps(params, separators=(",", ":"), sort_keys=True)
            if params is not None
            else None,
            command["signature"],
            created_at,
        )
        with self._connect() as connection:
            cursor = connection.execute(INSERT_COMMAND, values)
        inserted = cursor.rowcount > 0
        if inserted:
            self._notify_waiter(command["install"])
        return inserted

    def deliver_commands(self, install_id: str, now: int | None = None) -> list[dict]:
        """Commandes a livrer, marquees delivrees avant l'envoi de la reponse.

        Une commande sans resultat est livree a nouveau apres un delai de
        grace, pour qu'une reponse perdue ou une signature refusee ne la
        consomme pas. Apres quelques tentatives sans resultat, elle est close
        en erreur au lieu d'etre relivree jusqu'a son expiration.
        """
        current = int(time.time()) if now is None else now
        self._purge_if_due()
        delivered_at = _timestamp(current)
        retry_before = _timestamp(current - COMMAND_REDELIVERY)
        with self._connect() as connection:
            connection.row_factory = sqlite3.Row
            connection.execute(
                SQL_ABANDON_COMMANDS,
                (
                    COMMAND_NO_RESULT,
                    install_id,
                    current,
                    retry_before,
                    COMMAND_MAX_DELIVERIES,
                ),
            )
            rows = connection.execute(
                SQL_DELIVER_COMMANDS,
                (
                    delivered_at,
                    install_id,
                    current,
                    retry_before,
                    COMMAND_MAX_DELIVERIES,
                ),
            ).fetchall()
        return [_command_payload(row) for row in rows]

    def release_commands(self, install_id: str, command_ids: list[str]) -> int:
        """Remet a livrer les commandes dont la reponse n'est pas partie."""
        released = 0
        with self._connect() as connection:
            for command_id in command_ids:
                cursor = connection.execute(
                    SQL_RELEASE_COMMANDS, (install_id, command_id)
                )
                released += cursor.rowcount
        return released

    def _purge_if_due(self) -> None:
        """Purge les commandes anciennes au plus une fois par heure."""
        now = time.monotonic()
        with self._purge_lock:
            if now < self._next_purge:
                return
            self._next_purge = now + COMMAND_PURGE_INTERVAL
        self.purge_commands()

    def record_result(
        self, install_id: str, command_id: str, status: str, detail: str
    ) -> bool:
        with self._connect() as connection:
            cursor = connection.execute(
                SQL_COMMAND_RESULT, (status, detail, command_id, install_id)
            )
        return cursor.rowcount > 0

    def owns_command(self, install_id: str, command_id: str) -> bool:
        with self._connect() as connection:
            row = connection.execute(
                SQL_COMMAND_OWNER, (command_id, install_id)
            ).fetchone()
        return row is not None

    def set_command_log(self, install_id: str, command_id: str, path: str) -> bool:
        with self._connect() as connection:
            cursor = connection.execute(SQL_COMMAND_LOG, (path, command_id, install_id))
        return cursor.rowcount > 0

    def command_log(self, install_id: str, command_id: str) -> str | None:
        with self._connect() as connection:
            row = connection.execute(
                SQL_COMMAND_LOGS, (command_id, install_id)
            ).fetchone()
        return row[0] if row else None

    def commands(self, limit: int = MAX_COMMANDS) -> list[dict]:
        self.purge_commands()
        return [_command_row(row) for row in self._rows(SQL_COMMANDS, limit)]

    def purge_commands(self, days: int = COMMAND_RETENTION_DAYS) -> int:
        cutoff = (datetime.now(UTC) - timedelta(days=days)).isoformat(
            timespec="seconds"
        )
        with self._connect() as connection:
            rows = connection.execute(SQL_PURGE_COMMANDS, (cutoff,)).fetchall()
            for command_id, _ in rows:
                connection.execute(DELETE_COMMAND, (command_id,))
        for _, path in rows:
            _remove_log(path)
        return len(rows)


class RateLimiter:
    """Fenetre glissante par cle, avec un nombre de cles borne.

    Les cles fournies par des endpoints publics ne sont jamais supprimees
    d'elles-memes : au-dela de ``max_keys``, les plus anciennes expirees sont
    oubliees puis les plus anciennes cles sont evincees.
    """

    def __init__(
        self,
        limit: int = RATE_LIMIT,
        window: int = RATE_WINDOW,
        max_keys: int = MAX_RATE_KEYS,
    ) -> None:
        self.limit = limit
        self.window = window
        self.max_keys = max_keys
        self._hits: dict[str, deque[float]] = {}
        self._lock = threading.Lock()

    def allow(self, key: str) -> bool:
        now = time.time()
        with self._lock:
            hits = self._hits.get(key)
            if hits is None:
                self._make_room(now)
                hits = self._hits[key] = deque()
            else:
                self._expire(hits, now)
            if len(hits) >= self.limit:
                return False
            hits.append(now)
            return True

    def _expire(self, hits: deque[float], now: float) -> None:
        while hits and now - hits[0] > self.window:
            hits.popleft()

    def _make_room(self, now: float) -> None:
        if len(self._hits) < self.max_keys:
            return
        for name in [
            name
            for name, hits in self._hits.items()
            if not hits or now - hits[-1] > self.window
        ]:
            del self._hits[name]
        while len(self._hits) >= self.max_keys:
            oldest = min(self._hits, key=lambda name: self._hits[name][-1])
            del self._hits[oldest]


def _event_fields(payload: dict) -> tuple:
    return (
        str(payload.get("install", "")),
        str(payload.get("event", "")),
        str(payload.get("version", "")),
        str(payload.get("os", "")),
        _identity(payload.get("host")),
        _identity(payload.get("cesar")),
        _health(payload.get("health")),
    )


def _health(value) -> str | None:
    """Etat de sante connu, ou None si le client n'en envoie pas."""
    if value is None:
        return None
    text = str(value)
    return text if text in HEALTH else None


def _identity(value) -> str | None:
    """Identite d'assistance nettoyee, ou None si elle est invalide."""
    if value is None:
        return None
    text = str(value)
    return text if IDENTITY_RE.fullmatch(text) else None


def _first_error(fields: tuple) -> str | None:
    install, name, version, platform = fields[:4]
    if not INSTALL_RE.fullmatch(install):
        return "bad_install"
    if name not in EVENTS:
        return "bad_event"
    return _platform_error(version, platform)


def _platform_error(version: str, platform: str) -> str | None:
    if not VERSION_RE.fullmatch(version):
        return "bad_version"
    if platform not in PLATFORMS:
        return "bad_os"
    return None


def _valid_message(payload: dict) -> tuple[str, str] | None:
    """Titre et texte nettoyes, ou None si le message est invalide."""
    title = _text_field(payload, "title")
    message = _text_field(payload, "message")
    if not title or not message:
        return None
    if len(title) > MAX_MESSAGE_TITLE:
        return None
    if len(message) > MAX_MESSAGE_TEXT:
        return None
    return title, message


def _text_field(payload: dict, key: str) -> str:
    return str(payload.get(key, "")).strip()


def _integer_field(payload: dict, key: str) -> int | None:
    """Entier strict : un booleen ou une chaine n'est pas accepte."""
    value = payload.get(key)
    if isinstance(value, bool) or not isinstance(value, int):
        return None
    return value


def _bounded_wait(raw: str) -> float:
    """Duree de long-poll demandee, ramenee dans les bornes du serveur."""
    try:
        value = float(raw)
    except (TypeError, ValueError):
        return 0.0
    if value <= 0:
        return 0.0
    return min(value, MAX_AGENT_WAIT)


def _valid_command(payload: dict) -> dict | None:
    """Commande deja signee validee, ou None si un champ est hors contrat."""
    install = str(payload.get("install", ""))
    command_id = str(payload.get("id", ""))
    action = str(payload.get("action", ""))
    nonce = str(payload.get("nonce", ""))
    signature = str(payload.get("signature", ""))
    issued_at = _integer_field(payload, "issuedAt")
    expires_at = _integer_field(payload, "expiresAt")
    if not INSTALL_RE.fullmatch(install):
        return None
    if not COMMAND_ID_RE.fullmatch(command_id):
        return None
    if action not in COMMAND_ACTIONS:
        return None
    if not _lifetime_ok(issued_at, expires_at):
        return None
    if not NONCE_RE.fullmatch(nonce):
        return None
    if not SIGNATURE_RE.fullmatch(signature):
        return None
    params = _valid_params(payload.get("params"))
    if params is False:
        return None
    command = {
        "install": install,
        "id": command_id,
        "action": action,
        "issuedAt": issued_at,
        "expiresAt": expires_at,
        "nonce": nonce,
        "signature": signature,
    }
    if params is not None:
        command["params"] = params
    return command


def _valid_params(value) -> dict | None | bool:
    """Parametres signes : objet JSON borne, ou ``False`` si invalide."""
    if value is None:
        return None
    if not isinstance(value, dict):
        return False
    try:
        encoded = json.dumps(value, separators=(",", ":"), sort_keys=True)
    except (TypeError, ValueError):
        return False
    if len(encoded.encode("utf-8")) > MAX_COMMAND_PARAMS:
        return False
    return value


def _lifetime_ok(issued_at: int | None, expires_at: int | None) -> bool:
    if issued_at is None or expires_at is None:
        return False
    return 0 < expires_at - issued_at <= MAX_COMMAND_LIFETIME


def _timestamp(epoch: int) -> str:
    return datetime.fromtimestamp(epoch, UTC).isoformat(timespec="seconds")


def _command_payload(row: sqlite3.Row) -> dict:
    payload = {
        "id": row["id"],
        "action": row["action"],
        "issuedAt": row["issued_at"],
        "expiresAt": row["expires_at"],
        "nonce": row["nonce"],
        "signature": row["signature"],
    }
    raw = row["params"]
    if raw:
        try:
            payload["params"] = json.loads(raw)
        except json.JSONDecodeError:
            return payload
    return payload


def _command_row(row: sqlite3.Row) -> dict:
    raw = row["params"]
    try:
        params = json.loads(raw) if raw else None
    except json.JSONDecodeError:
        params = None
    return {
        "install": row["install_id"],
        "id": row["id"],
        "action": row["action"],
        "params": params,
        "status": row["status"],
        "detail": row["detail"] or "",
        "created_at": row["created_at"],
        "delivered_at": row["delivered_at"],
        "has_log": bool(row["log_path"]),
    }


def _remove_log(path: str | None) -> None:
    if not path:
        return
    try:
        Path(path).unlink()
    except OSError:
        pass


def _valid_result(payload: dict) -> dict | None:
    install = str(payload.get("install", ""))
    command_id = str(payload.get("id", ""))
    status = str(payload.get("status", ""))
    detail = str(payload.get("detail", ""))
    if not INSTALL_RE.fullmatch(install):
        return None
    if not COMMAND_ID_RE.fullmatch(command_id):
        return None
    if status not in COMMAND_STATUSES:
        return None
    if len(detail) > MAX_COMMAND_DETAIL:
        return None
    return {"install": install, "id": command_id, "status": status, "detail": detail}


class Handler(BaseHTTPRequestHandler):
    server_version = "checkmate-stats"
    store: Store
    ingest_key: str
    dashboard_user: str | None
    dashboard_password: str | None
    limiter: RateLimiter
    agent_limiter: RateLimiter
    agent_ip_limiter: RateLimiter
    log_dir: Path

    def log_message(self, fmt: str, *args) -> None:
        # Pas d'adresse IP dans les journaux.
        logger.info("%s", fmt % args)

    def _send(
        self,
        status: int,
        body: bytes,
        content_type: str,
        headers: dict[str, str] | None = None,
    ) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Referrer-Policy", "no-referrer")
        for name, value in (headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        self.wfile.write(body)

    def _json(self, status: int, payload: dict) -> None:
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self._send(status, body, "application/json; charset=utf-8")

    def _authorized(self) -> bool:
        if not self.dashboard_password:
            self._json(503, {"error": "dashboard_disabled"})
            return False
        credentials = self._basic_credentials()
        if credentials is None:
            return False
        return self._match_credentials(*credentials)

    def _basic_credentials(self) -> tuple[str, str] | None:
        header = self.headers.get("Authorization", "")
        if not header.startswith("Basic "):
            self._challenge()
            return None
        decoded = self._decode_basic(header)
        if decoded is None:
            return None
        user, _, password = decoded.partition(":")
        return user, password

    def _decode_basic(self, header: str) -> str | None:
        import base64

        try:
            return base64.b64decode(header[6:]).decode("utf-8")
        except (ValueError, UnicodeDecodeError):
            self._challenge()
            return None

    def _match_credentials(self, user: str, password: str) -> bool:
        expected_user = self.dashboard_user or ""
        if hmac.compare_digest(user, expected_user) and hmac.compare_digest(
            password, self.dashboard_password
        ):
            return True
        self._challenge()
        return False

    def _challenge(self) -> None:
        self.send_response(401)
        self.send_header("WWW-Authenticate", 'Basic realm="CheckMate stats"')
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_GET(self) -> None:
        path = self.path.split("?", 1)[0]
        if path == "/health":
            self._json(200, {"ok": True})
            return
        if path == MESSAGES_PATH:
            self._json(200, {"messages": self.store.messages()})
            return
        if path == AGENT_COMMANDS_PATH:
            self._deliver_commands()
            return
        if self._authorized():
            self._route_get(path)

    def _deliver_commands(self) -> None:
        query = parse_qs(urlparse(self.path).query)
        install = query.get("install", [""])[0]
        if not INSTALL_RE.fullmatch(install):
            self._reject(400, "bad_install")
            return
        version = query.get("version", [""])[0]
        if version and not VERSION_RE.fullmatch(version):
            self._reject(400, "bad_version")
            return
        if not self.agent_ip_limiter.allow(f"ip:{self.client_address[0]}"):
            self._reject(429, "rate_limited")
            return
        if not self.agent_limiter.allow(f"install:{install}"):
            self._reject(429, "rate_limited")
            return
        self.store.touch_device(install)
        commands = self._wait_for_commands(install, query)
        try:
            self._json(200, {"commands": commands})
        except OSError:
            # Reponse perdue : ces commandes restent a livrer.
            self.store.release_commands(
                install, [command["id"] for command in commands]
            )

    def _wait_for_commands(self, install: str, query: dict) -> list[dict]:
        """Long-poll borne : rend des qu'une commande est disponible.

        Une interrogation ouverte est bien moins couteuse qu'un sondage toutes
        les 60 s et ramene la latence d'une commande a une seconde environ.
        Le delai est plafonne pour ne jamais immobiliser un fil trop longtemps.
        """
        wait = _bounded_wait(query.get("wait", ["0"])[0])
        if wait <= 0:
            return self.store.deliver_commands(install)
        deadline = time.monotonic() + wait
        while True:
            event = self.store.waiter(install)
            commands = self.store.deliver_commands(install)
            if commands:
                event.clear()
                return commands
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return []
            event.wait(min(remaining, AGENT_WAIT_STEP))
            event.clear()

    def _route_get(self, path: str) -> None:
        if path == "/api/stats":
            self._json(200, self.store.summary())
            return
        if path == "/api/devices":
            self._json(200, {"devices": self.store.devices()})
            return
        if path in {"/", "/stats"}:
            self._serve_dashboard()
            return
        if path == COMMANDS_PATH:
            self._json(200, {"commands": self.store.commands()})
            return
        if path == COMMAND_LOG_PATH:
            self._download_command_log()
            return
        self._json(404, {"error": "not_found"})

    def _download_command_log(self) -> None:
        query = parse_qs(urlparse(self.path).query)
        install = query.get("install", [""])[0]
        command_id = query.get("id", [""])[0]
        if not INSTALL_RE.fullmatch(install) or not COMMAND_ID_RE.fullmatch(command_id):
            self._reject(400, "bad_id")
            return
        path = self.store.command_log(install, command_id)
        if not path:
            self._reject(404, "not_found")
            return
        try:
            body = Path(path).read_bytes()
        except OSError:
            self._reject(404, "not_found")
            return
        self._send(
            200,
            body,
            "application/octet-stream",
            {
                "Content-Disposition": f'attachment; filename="{command_id}-{install}.bin"'
            },
        )

    def _serve_dashboard(self) -> None:
        self._send(200, DASHBOARD_HTML.encode("utf-8"), "text/html; charset=utf-8")

    def do_POST(self) -> None:
        path = self.path.split("?", 1)[0]
        if path == MESSAGES_PATH:
            self._create_message()
            return
        if path == EVENT_PATH:
            self._create_event()
            return
        if path == AGENT_COMMANDS_PATH:
            self._enqueue_command()
            return
        if path == AGENT_RESULT_PATH:
            self._command_result()
            return
        if path == AGENT_LOGS_PATH:
            self._command_logs()
            return
        self._reject(404, "not_found")

    def _enqueue_command(self) -> None:
        if not self._authorized():
            return
        payload = self._read_payload(MAX_COMMAND_BODY)
        if payload is None:
            return
        command = _valid_command(payload)
        if command is None:
            self._reject(400, "bad_command")
            return
        if not self.store.add_command(command):
            self._reject(409, "duplicate")
            return
        self._json(201, {"ok": True, "id": command["id"]})

    def _command_result(self) -> None:
        if not self.agent_ip_limiter.allow(f"ip:{self.client_address[0]}"):
            self._reject(429, "rate_limited")
            return
        payload = self._read_payload()
        if payload is None:
            return
        result = _valid_result(payload)
        if result is None:
            self._reject(400, "bad_result")
            return
        if not self.store.record_result(
            result["install"], result["id"], result["status"], result["detail"]
        ):
            self._reject(404, "not_found")
            return
        self._json(200, {"ok": True})

    def _command_logs(self) -> None:
        if not self.agent_ip_limiter.allow(f"ip:{self.client_address[0]}"):
            self._reject(429, "rate_limited")
            return
        query = parse_qs(urlparse(self.path).query)
        install = query.get("install", [""])[0]
        command_id = query.get("id", [""])[0]
        if not INSTALL_RE.fullmatch(install):
            self._reject(400, "bad_install")
            return
        if not COMMAND_ID_RE.fullmatch(command_id):
            self._reject(400, "bad_id")
            return
        body = self._read_raw(MAX_AGENT_BODY)
        if body is None:
            return
        if not self.store.owns_command(install, command_id):
            self._reject(404, "not_found")
            return
        try:
            path = self._write_log(command_id, install, body)
        except OSError as error:
            logger.error("stockage des journaux impossible : %s", error)
            self._reject(500, "log_storage_unavailable")
            return
        if not self.store.set_command_log(install, command_id, str(path)):
            self._reject(404, "not_found")
            return
        self._json(201, {"ok": True})

    def _write_log(self, command_id: str, install: str, body: bytes) -> Path:
        self.log_dir.mkdir(parents=True, exist_ok=True)
        path = self.log_dir / f"{command_id}-{install}.bin"
        path.write_bytes(body)
        return path

    def _create_event(self) -> None:
        if not self.limiter.allow(self.client_address[0]):
            self._reject(429, "rate_limited")
            return
        if not self._ingest_authorized():
            return
        payload = self._read_payload()
        if payload is not None:
            self._store_event(payload)

    def _create_message(self) -> None:
        if not self._authorized():
            return
        payload = self._read_payload()
        if payload is None:
            return
        message = _valid_message(payload)
        if message is None:
            self._reject(400, "bad_message")
            return
        self._json(201, self.store.add_message(*message))

    def _reject(self, status: int, error: str) -> None:
        self._json(status, {"error": error})

    def _ingest_authorized(self) -> bool:
        if not self.ingest_key:
            return True
        provided = self.headers.get("X-CheckMate-Key", "")
        if hmac.compare_digest(provided, self.ingest_key):
            return True
        self._reject(401, "bad_key")
        return False

    def _read_length(self) -> int:
        try:
            return int(self.headers.get("Content-Length", "0"))
        except ValueError:
            return 0

    def _read_payload(self, limit: int = MAX_BODY) -> dict | None:
        length = self._read_length()
        if length <= 0 or length > limit:
            self._reject(400, "bad_size")
            return None
        payload = self._parse_payload(length)
        if not isinstance(payload, dict):
            self._reject(400, "bad_payload")
            return None
        return payload

    def _parse_payload(self, length: int):
        try:
            return json.loads(self.rfile.read(length))
        except (json.JSONDecodeError, UnicodeDecodeError):
            self._reject(400, "bad_json")
            return None

    def _read_raw(self, limit: int) -> bytes | None:
        """Corps brut borne : lit au plus ``limit + 1`` octets pour trancher."""
        length = self._read_length()
        if length <= 0:
            self._reject(400, "bad_size")
            return None
        body = self.rfile.read(min(length, limit + 1))
        if len(body) > limit:
            self.close_connection = True
            self._reject(413, "too_large")
            return None
        return body

    def _store_event(self, payload: dict) -> None:
        fields = _event_fields(payload)
        error = _first_error(fields)
        if error is not None:
            self._reject(400, error)
            return
        inserted = self.store.record(*fields)
        self._json(202, {"ok": True, "duplicate": not inserted})

    def do_DELETE(self) -> None:
        if not self._authorized():
            return
        message_id = _query_id(self.path)
        if message_id is None:
            self._reject(400, "bad_id")
            return
        if not self.store.delete_message(message_id):
            self._reject(404, "not_found")
            return
        self._json(200, {"ok": True})


def _query_id(path: str) -> int | None:
    query = parse_qs(urlparse(path).query)
    raw = query.get("id", [""])[0]
    return int(raw) if raw.isdigit() else None


DASHBOARD_HTML = """<!doctype html>
<html lang="fr">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>CheckMate - statistiques</title>
<style>
  :root {
    --bg: #f4f1ea;
    --card: #fffdf8;
    --ink: #1f1b16;
    --muted: #6f665a;
    --line: #e4ddd0;
    --accent: #b4472a;
  }
  * { box-sizing: border-box; }
  body {
    margin: 0; padding: 40px 24px 72px;
    background: var(--bg); color: var(--ink);
    font: 15px/1.5 ui-sans-serif, system-ui, -apple-system, "Segoe UI",
    sans-serif;
  }
  main { max-width: 980px; margin: 0 auto; }
  h1 { font-size: 26px; margin: 0 0 4px; letter-spacing: -0.02em; }
  .sub { color: var(--muted); margin-bottom: 32px; }
  .grid { display: grid; gap: 14px; grid-template-columns: repeat(auto-fit,
  minmax(160px, 1fr)); }
  .card { background: var(--card); border: 1px solid var(--line);
  border-radius: 14px; padding: 18px 20px; }
  .label { font-size: 12px; text-transform: uppercase; letter-spacing: .08em;
  color: var(--muted); }
  .value { font-size: 32px; font-weight: 650; margin-top: 6px;
  font-variant-numeric: tabular-nums; }
  section { margin-top: 32px; }
  h2 { font-size: 15px; font-weight: 600; margin: 0 0 12px; }
  .chart { display: flex; align-items: flex-end; gap: 4px; height: 160px;
  padding: 16px; background: var(--card); border: 1px solid var(--line);
  border-radius: 14px; }
  .bar { flex: 1; background: var(--accent); border-radius: 3px 3px 0 0;
  min-height: 2px; opacity: .85; }
  .bar:hover { opacity: 1; }
  table { width: 100%; border-collapse: collapse; background: var(--card);
  border: 1px solid var(--line); border-radius: 14px; overflow: hidden; }
  th, td { text-align: left; padding: 10px 16px; border-bottom: 1px solid
  var(--line); }
  tr:last-child td { border-bottom: 0; }
  th { font-size: 12px; text-transform: uppercase; letter-spacing: .08em;
  color: var(--muted); font-weight: 500; }
  .empty { color: var(--muted); }
  .composer { display: grid; gap: 10px; padding: 16px; background: var(--card);
  border: 1px solid var(--line); border-radius: 14px; }
  .composer input, .composer textarea { width: 100%; padding: 10px 12px;
  border: 1px solid var(--line); border-radius: 10px; font: inherit;
  background: #fff; color: var(--ink); }
  .composer textarea { resize: vertical; }
  .composer button { justify-self: start; padding: 10px 16px; border: 0;
  border-radius: 999px; background: var(--accent); color: #fff; font: inherit;
  font-weight: 600; cursor: pointer; }
  .composer button:disabled { opacity: .5; cursor: wait; }
  .message-text { white-space: pre-wrap; }
  .row-actions { text-align: right; }
  .link-button { border: 0; background: none; padding: 0; font: inherit;
  color: var(--accent); cursor: pointer; }
  a { color: var(--accent); }
</style>
<main>
  <h1>CheckMate</h1>
  <div class="sub" id="updated">Statistiques d'usage anonymes</div>

  <div class="grid">
    <div class="card"><div class="label">Utilisateurs</div><div class="value"
    id="installs">-</div></div>
    <div class="card"><div class="label">Signatures</div><div class="value"
    id="signatures">-</div></div>
    <div class="card"><div class="label">Signataires uniques</div><div
    class="value" id="signers">-</div></div>
  </div>

  <section>
    <h2>Signatures par jour (30 derniers jours)</h2>
    <div class="chart" id="chart"></div>
  </section>

  <section>
    <h2>Versions installees</h2>
    <table><thead><tr><th>Version</th><th>Installations</th></tr></thead><tbody
    id="versions"></tbody></table>
  </section>

  <section>
    <h2>Systemes</h2>
    <table><thead><tr><th>Systeme</th><th>Installations</th></tr></thead><tbody
    id="platforms"></tbody></table>
  </section>

  <section>
    <h2>Appareils</h2>
    <table><thead><tr><th>Machine</th><th>Compte CESAR</th><th>Etat</th>
    <th>Installation</th>
    <th>Version</th>
    <th>Systeme</th><th>Vu</th></tr></thead><tbody id="devices"></tbody></table>
  </section>

  <section>
    <h2>Commandes d'assistance</h2>
    <table><thead><tr><th>Installation</th><th>Action</th><th>Statut</th>
    <th>Detail</th><th>Date</th><th>Journal</th></tr></thead><tbody
    id="commands"></tbody></table>
  </section>

  <section>
    <h2>Diffusion a toutes les installations</h2>
    <form class="composer" id="broadcast">
      <input id="broadcast-title" maxlength="80" placeholder="Titre"
      required>
      <textarea id="broadcast-message" maxlength="400" rows="3"
      placeholder="Message affiche en notification..." required></textarea>
      <button type="submit" id="broadcast-send">Envoyer a tout le monde</button>
      <span class="empty" id="broadcast-status"></span>
    </form>
  </section>

  <section>
    <h2>Messages diffuses</h2>
    <table><thead><tr><th>Titre</th><th>Message</th><th>Envoye</th><th></th>
    </tr></thead><tbody id="broadcast-list"></tbody></table>
  </section>
</main>
<script>
function fill(id, value) { document.getElementById(id).textContent = value; }
function table(id, rows, key) {
  const body = document.getElementById(id);
  body.replaceChildren();
  if (!rows.length) {
    const tr = document.createElement("tr");
    const td = document.createElement("td");
    td.colSpan = 2; td.className = "empty"; td.textContent = "Aucune donnee";
    tr.append(td); body.append(tr); return;
  }
  for (const row of rows) {
    const tr = document.createElement("tr");
    const a = document.createElement("td"); a.textContent = row[key];
    const b = document.createElement("td"); b.textContent = row.installs;
    tr.append(a, b); body.append(tr);
  }
}
function healthLabel(value) {
  switch (value) {
    case "password": return "Mot de passe expire";
    case "credentials": return "Identifiants refuses";
    case "error": return "Erreur";
    case "ok": return "OK";
    default: return "-";
  }
}
function devices(rows) {
  const body = document.getElementById("devices");
  body.replaceChildren();
  if (!rows.length) {
    const tr = document.createElement("tr");
    const td = document.createElement("td");
    td.colSpan = 7; td.className = "empty"; td.textContent = "Aucun appareil";
    tr.append(td); body.append(tr); return;
  }
  for (const row of rows) {
    const tr = document.createElement("tr");
    const cells = [row.host || "-", row.cesar || "-", healthLabel(row.health),
      row.install_id, row.version, row.os, row.seen_at];
    for (const value of cells) {
      const td = document.createElement("td"); td.textContent = value; tr.append(td);
    }
    body.append(tr);
  }
}
function commandLog(row) {
  const td = document.createElement("td");
  if (!row.has_log) { td.textContent = "-"; return td; }
  const link = document.createElement("a");
  link.href = "api/commands/log?install=" + encodeURIComponent(row.install) +
    "&id=" + encodeURIComponent(row.id);
  link.textContent = "Telecharger";
  td.append(link);
  return td;
}
function commandRow(row) {
  const tr = document.createElement("tr");
  const date = new Date(row.created_at).toLocaleString("fr-FR");
  tr.append(cell(row.install, "message-text"), cell(row.action), cell(row.status),
    cell(row.detail || "-", "message-text"), cell(date), commandLog(row));
  return tr;
}
function renderCommands(commands) {
  const body = document.getElementById("commands");
  body.replaceChildren(...commands.map(commandRow));
  if (commands.length) return;
  const tr = document.createElement("tr");
  const td = cell("Aucune commande", "empty");
  td.colSpan = 6; tr.append(td); body.append(tr);
}
function loadCommands() {
  fetch("api/commands", {headers: {"Accept": "application/json"}})
    .then(r => r.ok ? r.json() : Promise.reject(r.status))
    .then(data => renderCommands(data.commands))
    .catch(() => renderCommands([]));
}
fetch("api/devices", {headers: {"Accept": "application/json"}})
  .then(r => r.ok ? r.json() : Promise.reject(r.status))
  .then(data => devices(data.devices))
  .catch(() => devices([]));
fetch("api/stats", {headers: {"Accept": "application/json"}})
  .then(r => r.ok ? r.json() : Promise.reject(r.status))
  .then(data => {
    fill("installs", data.totals.installs);
    fill("signatures", data.totals.signatures);
    fill("signers", data.totals.signers);
    const max = Math.max(1, ...data.series.map(d => d.signatures));
    const chart = document.getElementById("chart");
    chart.replaceChildren();
    for (const point of data.series) {
      const bar = document.createElement("div");
      bar.className = "bar";
      bar.style.height = (point.signatures / max * 100) + "%";
      bar.title = point.day + " : " + point.signatures + " signature(s)";
      chart.append(bar);
    }
    table("versions", data.versions, "version");
    table("platforms", data.platforms, "os");
    document.getElementById("updated").textContent =
      "Mis a jour le " + new Date(data.updated_at).toLocaleString("fr-FR");
  })
  .catch(() => {
    document.getElementById("updated").textContent =
      "Impossible de charger les statistiques.";
  });

const broadcastForm = document.getElementById("broadcast");
const broadcastStatus = document.getElementById("broadcast-status");

function cell(text, className) {
  const td = document.createElement("td");
  td.textContent = text;
  if (className) td.className = className;
  return td;
}

function removeMessage(id) {
  fetch("api/messages?id=" + id, {method: "DELETE"})
    .then(r => r.ok ? loadMessages() : Promise.reject(r.status))
    .catch(() => broadcastStatus.textContent = "Suppression refusee.");
}

function deleteButton(id) {
  const button = document.createElement("button");
  button.type = "button";
  button.className = "link-button";
  button.textContent = "Retirer";
  button.addEventListener("click", () => removeMessage(id));
  return button;
}

function messageRow(message) {
  const actions = document.createElement("td");
  actions.className = "row-actions";
  actions.append(deleteButton(message.id));
  const tr = document.createElement("tr");
  tr.append(cell(message.title), cell(message.message, "message-text"),
    cell(new Date(message.created_at).toLocaleString("fr-FR")), actions);
  return tr;
}

function renderMessages(messages) {
  const body = document.getElementById("broadcast-list");
  body.replaceChildren(...messages.map(messageRow));
  if (messages.length) return;
  const tr = document.createElement("tr");
  const td = cell("Aucun message pour le moment", "empty");
  td.colSpan = 4;
  tr.append(td);
  body.append(tr);
}

function loadMessages() {
  fetch("api/messages", {headers: {"Accept": "application/json"}})
    .then(r => r.ok ? r.json() : Promise.reject(r.status))
    .then(data => renderMessages(data.messages))
    .catch(() => broadcastStatus.textContent = "Liste indisponible.");
}

broadcastForm.addEventListener("submit", event => {
  event.preventDefault();
  const title = document.getElementById("broadcast-title").value.trim();
  const message = document.getElementById("broadcast-message").value.trim();
  fetch("api/messages", {
    method: "POST",
    headers: {"Content-Type": "application/json"},
    body: JSON.stringify({title, message})
  })
    .then(r => r.ok ? r.json() : Promise.reject(r.status))
    .then(() => {
      broadcastForm.reset();
      broadcastStatus.textContent = "Message envoye.";
      loadMessages();
    })
    .catch(() => broadcastStatus.textContent = "Envoi refuse.");
});

loadMessages();
loadCommands();
</script>
</html>
"""


def _handler_class(store, ingest_key, dashboard_user, password, log_dir):
    attributes = {
        "store": store,
        "ingest_key": ingest_key,
        "dashboard_user": dashboard_user,
        "dashboard_password": password,
        "limiter": RateLimiter(),
        "agent_limiter": RateLimiter(AGENT_RATE_LIMIT),
        "agent_ip_limiter": RateLimiter(AGENT_IP_RATE_LIMIT),
        "log_dir": Path(log_dir),
    }
    return type("BoundHandler", (Handler,), attributes)


def make_server(
    port: int,
    store: Store,
    *,
    ingest_key: str = "",
    dashboard_user: str = "checkmate",
    dashboard_password: str | None = None,
    log_dir: str | Path = "data/logs",
) -> ThreadingHTTPServer:
    handler = _handler_class(
        store, ingest_key, dashboard_user, dashboard_password, log_dir
    )
    return ThreadingHTTPServer(("0.0.0.0", port), handler)


def _configure_logging() -> None:
    logging.basicConfig(
        level=os.environ.get("LOG_LEVEL", "INFO"),
        format="%(asctime)s %(levelname)s %(message)s",
    )


def _server_options() -> dict:
    return {
        "ingest_key": os.environ.get("CHECKMATE_INGEST_KEY", ""),
        "dashboard_user": os.environ.get("CHECKMATE_DASHBOARD_USER", "checkmate"),
        "dashboard_password": (os.environ.get("CHECKMATE_DASHBOARD_PASSWORD") or None),
        "log_dir": os.environ.get("CHECKMATE_AGENT_LOGS", "data/logs"),
    }


def _server_from_env() -> tuple[ThreadingHTTPServer, int]:
    port = int(os.environ.get("PORT", "8099"))
    store = Store(os.environ.get("CHECKMATE_STATS_DB", "stats.sqlite3"))
    server = make_server(port, store, **_server_options())
    return server, port


def main() -> int:
    _configure_logging()
    server, port = _server_from_env()
    logger.info("collecteur a l'ecoute sur le port %s", port)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
