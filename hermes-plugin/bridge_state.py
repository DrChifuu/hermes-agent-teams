"""Durable bridge state: FIFO member inbox, directive dedup journal and tool policies.

Everything the bridge must not lose when the Hermes host (or `hermes-teamsd`) restarts
lives here in a single SQLite file:

* ``mail``       — per-member FIFO inbox for ``delivery="mail"`` directives. Rows are
                   deleted only after the effect that consumes them is confirmed.
* ``directives`` — at-most-once journal keyed by the stable ``directive_id`` (or the
                   daemon row id as fallback). A directive is claimed *before* its
                   effect runs, so a lost ACK / redelivery / restart never repeats it.
* ``policies``   — last declared ``tool_filter`` per ``(team, member)`` so a readonly
                   policy survives a restart instead of silently degrading to "no filter".

The store is safe to share between the poller, the reconcile loop and HTTP handlers:
one connection guarded by an ``RLock``. Any I/O failure degrades to an in-memory
database (logged) so a full disk never blocks turn delivery.
"""

from __future__ import annotations

import json
import logging
import os
import sqlite3
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

_log = logging.getLogger(__name__)


@dataclass(frozen=True)
class ClaimResult:
    """Outcome of claiming one directive in the durable journal.

    ``claimed`` is True only for the single writer allowed to run the effect. ``status`` is
    one of ``claimed`` / ``inflight`` / ``done``; ``expired`` marks an ``inflight`` row whose
    lease lapsed (previous process died mid-effect) and ``updated`` is the journal timestamp
    the caller must pass back to :meth:`BridgeState.retake_expired_directive` (t21/LEASE).
    """

    claimed: bool
    status: str
    expired: bool = False
    updated: float = 0.0
    # Journal progress (t28/LEASE): ``phase`` advances ``launching -> launched -> bound``
    # and ``sid`` is the child this directive already started, even if the bind never
    # completed. Both survive a process restart, so a retry can adopt instead of respawn.
    phase: str = ""
    sid: str = ""

_ENV_DB = "HERMES_TEAMS_STATE_DB"
_ENV_DIR = "HERMES_TEAMS_STATE_DIR"
_DEDUP_RETENTION_SECS = 7 * 24 * 3600
_DEDUP_MAX_ROWS = 50_000

_SCHEMA = """
CREATE TABLE IF NOT EXISTS mail (
    seq       INTEGER PRIMARY KEY AUTOINCREMENT,
    team_id   TEXT NOT NULL DEFAULT '',
    member    TEXT NOT NULL,
    workspace TEXT,
    directive TEXT NOT NULL,
    created   REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS mail_key ON mail(team_id, member, seq);

CREATE TABLE IF NOT EXISTS directives (
    key     TEXT PRIMARY KEY,
    status  TEXT NOT NULL,
    updated REAL NOT NULL,
    phase   TEXT NOT NULL DEFAULT '',
    sid     TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS directives_updated ON directives(updated);

CREATE TABLE IF NOT EXISTS proven_exits (
    sid TEXT PRIMARY KEY, team TEXT NOT NULL, member TEXT NOT NULL, workspace TEXT NOT NULL, identity TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS writer_runtime (
    sid TEXT PRIMARY KEY, runtime TEXT NOT NULL, witness TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS cancellations (
    sid TEXT PRIMARY KEY, writer_key TEXT NOT NULL, owner TEXT NOT NULL,
    directive TEXT NOT NULL, witness TEXT NOT NULL, applied INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS terminal_outbox (
    sid TEXT PRIMARY KEY, reason TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS writers (
    key TEXT PRIMARY KEY, team TEXT NOT NULL, member TEXT NOT NULL,
    task TEXT, sid TEXT, identity TEXT NOT NULL, workspace TEXT NOT NULL,
    UNIQUE(team, member), UNIQUE(team, task)
);
CREATE TABLE IF NOT EXISTS policies (
    team_id TEXT NOT NULL DEFAULT '',
    member  TEXT NOT NULL,
    policy  TEXT NOT NULL,
    updated REAL NOT NULL,
    PRIMARY KEY (team_id, member)
);
"""


def default_state_path() -> Path:
    """Resolve the on-disk journal used by a real plugin instance.

    Without an explicit location we never guess a home directory: a Hermes host sets
    ``HERMES_HOME`` (or exposes ``hermes_constants.get_hermes_home()``). Anything else
    runs with an in-memory journal so stray scripts/tests cannot touch live state.
    """
    explicit = (os.environ.get(_ENV_DB) or "").strip()
    if explicit:
        return Path(explicit)
    base = (os.environ.get(_ENV_DIR) or "").strip()
    if base:
        return Path(base) / "bridge-state.sqlite3"
    home = (os.environ.get("HERMES_HOME") or "").strip()
    if not home:
        try:
            from hermes_constants import get_hermes_home

            home = str(get_hermes_home() or "").strip()
        except Exception:  # noqa: BLE001
            home = ""
    if not home:
        return Path(":memory:")
    return Path(home) / "agent-teams" / "bridge-state.sqlite3"


class BridgeState:
    """SQLite-backed durable state with a fail-soft in-memory fallback."""

    def __init__(self, path: str | Path | None = None) -> None:
        self._lock = threading.RLock()
        self._conn: sqlite3.Connection | None = None
        self._degraded = False
        if path is None:
            # Unit tests must never write to the live Hermes home: pytest sets
            # PYTEST_CURRENT_TEST and `python3 -m unittest` runs with argv[0] inside
            # the unittest package. A real Hermes host matches neither.
            import sys as _sys

            argv0 = str(_sys.argv[0]) if _sys.argv else ""
            if os.environ.get("PYTEST_CURRENT_TEST") or "unittest" in argv0:
                path = ":memory:"
            else:
                path = default_state_path()
        self._path = str(path)

    # ------------------------------------------------------------------ plumbing
    def _connect(self) -> sqlite3.Connection:
        if self._conn is not None:
            return self._conn
        with self._lock:
            if self._conn is not None:
                return self._conn
            try:
                if self._path != ":memory:":
                    Path(self._path).parent.mkdir(parents=True, exist_ok=True)
                conn = sqlite3.connect(self._path, check_same_thread=False, timeout=5.0)
                conn.executescript(_SCHEMA)
                # Forward migration for journals created before t28 (no `phase`/`sid`).
                cols = {row[1] for row in conn.execute("PRAGMA table_info(directives)")}
                for column in ("phase", "sid"):
                    if column not in cols:
                        conn.execute(
                            f"ALTER TABLE directives ADD COLUMN {column} TEXT NOT NULL DEFAULT ''"
                        )
                conn.commit()
                self._prune(conn)
                self._conn = conn
            except Exception as exc:  # noqa: BLE001
                _log.warning("bridge state %s unavailable (%s); using in-memory journal", self._path, exc)
                self._degraded = True
                conn = sqlite3.connect(":memory:", check_same_thread=False)
                conn.executescript(_SCHEMA)
                conn.commit()
                self._conn = conn
            return self._conn

    @staticmethod
    def _prune(conn: sqlite3.Connection) -> None:
        cutoff = time.time() - _DEDUP_RETENTION_SECS
        conn.execute("DELETE FROM directives WHERE updated < ?", (cutoff,))
        row = conn.execute("SELECT COUNT(*) FROM directives").fetchone()
        if row and int(row[0]) > _DEDUP_MAX_ROWS:
            conn.execute(
                "DELETE FROM directives WHERE key IN ("
                " SELECT key FROM directives ORDER BY updated ASC LIMIT ?)",
                (int(row[0]) - _DEDUP_MAX_ROWS,),
            )
        conn.commit()

    @property
    def degraded(self) -> bool:
        return self._degraded

    def close(self) -> None:
        with self._lock:
            if self._conn is not None:
                try:
                    self._conn.close()
                finally:
                    self._conn = None

    # ---------------------------------------------------------------------- mail
    def enqueue_mail(
        self,
        team_id: str,
        member: str,
        workspace: str,
        directive: dict[str, Any],
    ) -> int:
        conn = self._connect()
        payload = json.dumps(directive, ensure_ascii=False, default=str)
        with self._lock:
            cur = conn.execute(
                "INSERT INTO mail(team_id, member, workspace, directive, created) VALUES (?,?,?,?,?)",
                (team_id or "", member or "", workspace or "", payload, time.time()),
            )
            conn.commit()
            return int(cur.lastrowid or 0)

    def pending_mail(self, team_id: str, member: str, *, limit: int = 1000) -> list[dict[str, Any]]:
        conn = self._connect()
        with self._lock:
            rows = conn.execute(
                "SELECT seq, workspace, directive FROM mail "
                "WHERE team_id = ? AND member = ? ORDER BY seq ASC LIMIT ?",
                (team_id or "", member or "", int(limit)),
            ).fetchall()
        out: list[dict[str, Any]] = []
        for seq, workspace, payload in rows:
            try:
                directive = json.loads(payload)
            except (TypeError, ValueError):
                directive = {"message": str(payload)}
            out.append({"seq": int(seq), "workspace": workspace or "", "directive": directive})
        return out

    def ack_mail(self, seqs: list[int]) -> int:
        clean = [int(s) for s in seqs if s is not None]
        if not clean:
            return 0
        conn = self._connect()
        placeholders = ",".join("?" for _ in clean)
        with self._lock:
            cur = conn.execute(f"DELETE FROM mail WHERE seq IN ({placeholders})", clean)
            conn.commit()
            return int(cur.rowcount or 0)

    # -------------------------------------------------------------- dedup journal
    def reserve_writer(self, key, team, member, identity, workspace):
        # SQLite uniqueness also fences competing bridge instances. No TTL: elapsed
        # time alone is never proof of death, even before the runtime returned a SID.
        with self._lock, self._connect() as db:
            if self._degraded:
                raise RuntimeError('writer journal unavailable')
            db.execute('INSERT INTO writers(key,team,member,task,identity,workspace) VALUES(?,?,?,?,?,?)',
                       (key, team, member, identity.get('task_id'), json.dumps(identity), workspace))
            db.execute("UPDATE directives SET phase='launching',sid='',updated=? WHERE key=?",
                       (time.time(), key))

    def writers(self):
        with self._lock:
            rows = self._connect().execute('SELECT key,team,member,sid,identity,workspace FROM writers').fetchall()
            return [(key, team, member, sid, json.loads(identity), ws)
                    for key, team, member, sid, identity, ws in rows]

    def remember_runtime(self, sid, runtime, witness):
        with self._lock, self._connect() as db:
            db.execute('INSERT OR IGNORE INTO writer_runtime VALUES(?,?,?)', (sid, runtime, witness))

    def runtime(self, sid):
        with self._lock:
            return self._connect().execute('SELECT runtime,witness FROM writer_runtime WHERE sid=?',
                                           (sid,)).fetchone() or ('', '')

    def begin_cancel(self, sid, directive, witness):
        with self._lock, self._connect() as db:
            db.execute('INSERT OR IGNORE INTO cancellations(sid,writer_key,owner,directive,witness) '
                       'SELECT sid,key,identity,?,? FROM writers WHERE sid=?',
                       (json.dumps(directive), witness, sid))
            if not self.cancel_record(sid):
                raise RuntimeError('cancel without durable writer')

    def cancel_record(self, sid):
        with self._lock:
            row = self._connect().execute('SELECT directive,witness,applied FROM cancellations WHERE sid=?',
                                          (sid,)).fetchone()
            return (json.loads(row[0]), row[1], bool(row[2])) if row else None

    def stage_terminal(self, sid, reason):
        with self._lock, self._connect() as db:
            db.execute('INSERT OR IGNORE INTO terminal_outbox SELECT sid,? FROM writers WHERE sid=?',
                       (reason, sid))

    def terminal_outbox(self):
        with self._lock:
            return dict(self._connect().execute('SELECT sid,reason FROM terminal_outbox'))

    def proven_exit(self, sid):
        with self._lock:
            row = self._connect().execute('SELECT team,member,workspace,identity FROM proven_exits WHERE sid=?',
                                          (sid,)).fetchone()
            return (*row[:3], json.loads(row[3])) if row else None

    def release_writer(self, sid):
        if sid:
            with self._lock, self._connect() as db:
                db.execute('UPDATE cancellations SET applied=1 WHERE sid=? AND writer_key IN '
                           '(SELECT key FROM writers WHERE sid=?)', (sid, sid))
                db.execute('INSERT OR IGNORE INTO proven_exits SELECT sid,team,member,workspace,identity '
                           'FROM writers WHERE sid=?', (sid,))
                db.execute('DELETE FROM writer_runtime WHERE sid=?', (sid,))
                db.execute('DELETE FROM writers WHERE sid=?', (sid,))
                db.execute('DELETE FROM terminal_outbox WHERE sid=?', (sid,))

    def claim_directive(self, key: str, *, lease_secs: float | None = None) -> ClaimResult:
        """Atomically claim a directive for the single writer that may run it.

        ``done`` and a *fresh* ``inflight`` claim are never re-runnable; only a ``failed``
        row — or an ``inflight`` row whose lease expired (the process died mid-effect) — can
        be retaken, and the caller decides that from durable evidence (t21/LEASE).
        """
        if not key:
            return ClaimResult(True, "claimed")
        conn = self._connect()
        now = time.time()
        with self._lock:
            row = conn.execute(
                "SELECT status, updated, phase, sid FROM directives WHERE key = ?", (key,)
            ).fetchone()
            if row is None:
                cur = conn.execute(
                    "INSERT OR IGNORE INTO directives(key, status, updated) VALUES (?,?,?)",
                    (key, "inflight", now),
                )
                conn.commit()
                if int(cur.rowcount or 0) == 1:
                    return ClaimResult(True, "claimed", updated=now)
                row = conn.execute(
                    "SELECT status, updated, phase, sid FROM directives WHERE key = ?", (key,)
                ).fetchone()
                if row is None:  # pragma: no cover - defensive
                    return ClaimResult(False, "inflight", updated=now)
            status, updated = str(row[0]), float(row[1])
            phase, sid = str(row[2] or ""), str(row[3] or "")
            if status == "done":
                return ClaimResult(False, "done", updated=updated, phase=phase, sid=sid)
            if status == "failed":
                # t28/LEASE: a failed effect is *not* proof that nothing happened (the bind
                # may have landed before the response was lost). The caller must reconcile
                # durable evidence before retaking; it never relaunches blindly.
                return ClaimResult(
                    False, "failed", expired=True, updated=updated, phase=phase, sid=sid
                )
            expired = lease_secs is not None and (now - updated) > float(lease_secs)
            return ClaimResult(False, "inflight", expired=expired, updated=updated, phase=phase, sid=sid)

    def note_directive_progress(
        self, key: str, *, phase: str | None = None, sid: str | None = None
    ) -> None:
        """Durably record that an effect started / which child it started (t28/LEASE).

        Called *before* a launch (`phase=launching`), right after it (`phase=launched`,
        `sid=...`) and after a confirmed bind (`phase=bound`). A crash between any two
        steps leaves enough evidence for the retry path to adopt the live child instead of
        spawning a duplicate. Refreshing `updated` also renews the lease of a live effect.
        """
        if not key:
            return
        conn = self._connect()
        sets = ["updated = ?"]
        args: list[Any] = [time.time()]
        if phase is not None:
            sets.append("phase = ?")
            args.append(phase)
        if sid is not None:
            sets.append("sid = ?")
            args.append(sid)
        args.append(key)
        with self._lock:
            with conn:
                conn.execute(f"UPDATE directives SET {', '.join(sets)} WHERE key = ?", args)
                if phase == 'launched':
                    if sid:
                        conn.execute('UPDATE writers SET sid=? WHERE key=?', (sid, key))
                    else:
                        conn.execute('DELETE FROM writers WHERE key=?', (key,))

    def directive_progress(self, key: str) -> tuple[str, str, float]:
        """Return `(phase, sid, updated)` for a journal row; empty strings if absent."""
        if not key:
            return "", "", 0.0
        conn = self._connect()
        with self._lock:
            row = conn.execute(
                "SELECT phase, sid, updated FROM directives WHERE key = ?", (key,)
            ).fetchone()
        if row is None:
            return "", "", 0.0
        return str(row[0] or ""), str(row[1] or ""), float(row[2] or 0.0)

    def retake_expired_directive(
        self,
        key: str,
        *,
        updated_before: float,
        allow_failed: bool = False,
    ) -> bool:
        """Compare-and-swap retake of one expired ``inflight`` (or reconciled ``failed``) row.

        Two pollers that both observed the same row cannot both win: only the one whose
        ``updated`` still matches flips it back to ``inflight`` (t21/LEASE). A fresh retake
        clears ``phase``/``sid`` because it authorizes a brand-new launch.
        """
        if not key:
            return False
        statuses = ("inflight", "failed") if allow_failed else ("inflight",)
        placeholders = ",".join("?" for _ in statuses)
        conn = self._connect()
        with self._lock:
            cur = conn.execute(
                "UPDATE directives SET status = 'inflight', phase = '', sid = '', updated = ? "
                f"WHERE key = ? AND status IN ({placeholders}) AND updated = ?",
                (time.time(), key, *statuses, float(updated_before)),
            )
            conn.commit()
            return int(cur.rowcount or 0) == 1

    def settle_directive(self, key: str, status: str = "done") -> None:
        if not key:
            return
        conn = self._connect()
        with self._lock:
            conn.execute(
                "UPDATE directives SET status = ?, updated = ? WHERE key = ?",
                (status, time.time(), key),
            )
            conn.commit()

    def directive_status(self, key: str) -> str | None:
        conn = self._connect()
        with self._lock:
            row = conn.execute("SELECT status FROM directives WHERE key = ?", (key,)).fetchone()
        return str(row[0]) if row else None

    # ------------------------------------------------------------------ policies
    def save_policy(self, team_id: str, member: str, policy: dict[str, Any]) -> None:
        conn = self._connect()
        payload = json.dumps(policy, ensure_ascii=False, sort_keys=True)
        with self._lock:
            conn.execute(
                "INSERT INTO policies(team_id, member, policy, updated) VALUES (?,?,?,?) "
                "ON CONFLICT(team_id, member) DO UPDATE SET policy = excluded.policy, "
                "updated = excluded.updated",
                (team_id or "", member or "", payload, time.time()),
            )
            conn.commit()

    def load_policy(self, team_id: str, member: str) -> dict[str, Any] | None:
        """Return the persisted policy, ``None`` when never declared.

        Raises ``ValueError`` when a persisted row is corrupt, so the caller can
        fail closed instead of launching the member unfiltered.
        """
        conn = self._connect()
        with self._lock:
            row = conn.execute(
                "SELECT policy FROM policies WHERE team_id = ? AND member = ?",
                (team_id or "", member or ""),
            ).fetchone()
        if row is None:
            return None
        try:
            value = json.loads(row[0])
        except (TypeError, ValueError) as exc:
            raise ValueError("corrupt persisted tool policy") from exc
        if not isinstance(value, dict):
            raise ValueError("persisted tool policy is not an object")
        return value
