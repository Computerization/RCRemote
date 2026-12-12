"""Isolated Linux integration tests. All database and fence state is temporary."""

from contextlib import closing
import fcntl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import unittest


SCRIPT = Path(__file__).with_name("hub_db.py")


class HealthHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        status, body = self.server.health
        self.send_response(status)
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


class OperationsTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="rcrhub-ops-test-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.primary = self.root / "primary.sqlite3"
        self.standby = self.root / "standby.sqlite3"
        self.repo = self.root / "snapshots"
        self.secondary = self.root / "secondary"
        for database in (self.primary, self.standby):
            with closing(sqlite3.connect(database)) as db:
                db.executescript(
                    "CREATE TABLE devices (id TEXT); CREATE TABLE audit (action TEXT);"
                    "CREATE TABLE relay_revocations (fingerprint BLOB);"
                )
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), HealthHandler)
        self.server.health = (200, b"ok")
        self.health = f"http://127.0.0.1:{self.server.server_port}/api/v1/health"
        thread = threading.Thread(target=self.server.serve_forever)
        thread.start()
        self.addCleanup(self.stop_server, thread)

    def stop_server(self, thread):
        self.server.shutdown()
        thread.join()
        self.server.server_close()

    def run_ops(self, *args, repo=None, expected=0):
        command = [sys.executable, "-B", str(SCRIPT)]
        if repo is not None:
            command.extend(("--repository", str(repo)))
        result = subprocess.run([*command, *map(str, args)], capture_output=True, text=True, timeout=25)
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        return result.stdout

    def records(self, database):
        with closing(sqlite3.connect(database)) as db:
            return db.execute("SELECT id FROM devices ORDER BY id").fetchall()

    def snapshot(self):
        self.run_ops("backup", "--database", self.primary, repo=self.repo)
        return max(self.repo.glob("hub-*"))

    def test_wal_cycle_verified_import_retention_and_restore(self):
        with closing(sqlite3.connect(self.primary)) as db:
            db.execute("PRAGMA journal_mode=WAL")
            db.execute("INSERT INTO devices VALUES ('committed')")
            db.commit()
            db.execute("INSERT INTO devices VALUES ('pending')")
            self.run_ops("cycle", "--database", self.primary, repo=self.repo)
        bundle = max(self.repo.glob("hub-*"))
        self.assertEqual(self.records(bundle / "hub.sqlite3"), [("committed",)])
        self.run_ops("verify", bundle.name, repo=self.repo)
        expired = self.repo / "hub-20000101T000000Z-012345abcdef"
        shutil.copytree(bundle, expired)
        self.run_ops("prune", "--keep-days", 1, repo=self.repo)
        self.assertFalse(expired.exists())
        self.assertTrue(bundle.exists())

        for _ in range(2):
            self.run_ops("import", bundle, repo=self.secondary)
        self.run_ops("ready", "--database", self.standby, repo=self.secondary)
        self.run_ops(
            "restore", bundle.name, "--database", self.standby, "--confirm", "RESTORE-OFFLINE",
            repo=self.secondary,
        )
        self.assertEqual(self.records(self.standby), [("committed",)])
        self.assertEqual(len(list(self.root.glob(".hub-rollback-*.sqlite3"))), 1)

    def test_readiness_refuses_busy_stale_and_corrupt(self):
        bundle = self.snapshot()
        with Path(f"{self.standby}.lock").open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.run_ops("ready", "--database", self.standby, repo=self.repo, expected=1)
        sidecar = Path(f"{self.standby}-wal")
        sidecar.touch()
        self.run_ops("ready", "--database", self.standby, repo=self.repo, expected=1)
        sidecar.unlink()
        expired = bundle.rename(self.repo / "hub-20000101T000000Z-012345abcdef")
        self.run_ops("ready", "--database", self.standby, repo=self.repo, expected=1)
        expired.rename(bundle)
        with (bundle / "hub.sqlite3").open("ab") as broken:
            broken.write(b"corrupt")
        self.run_ops("ready", "--database", self.standby, repo=self.repo, expected=1)

    def test_health_and_fencing_before_promotion(self):
        with sqlite3.connect(self.primary) as db:
            db.execute("INSERT INTO devices VALUES ('restored')")
        self.snapshot()
        trace = self.root / "fence-trace"
        deny = self.root / "deny"
        helper = self.root / "fence-fixture"
        helper.write_text(
            "#!/usr/bin/env python3\n"
            "import json, pathlib, sys\n"
            "request = json.load(sys.stdin)\n"
            f"with open({str(trace)!r}, 'a') as out:\n"
            "    print(json.dumps(request), file=out)\n"
            f"if pathlib.Path({str(deny)!r}).exists() and request['operation'] == 'verify':\n"
            "    request['attempt'] = 'stale'\n"
            "print(json.dumps({**request, 'status': 'fenced'}))\n",
            encoding="utf-8",
        )
        helper.chmod(0o700)
        probe = ("--primary-health", self.health, "--interval", "1")
        promote = (
            "promote", "--database", self.standby, *probe,
            "--cluster", "fixture", "--primary", "primary", "--standby", "candidate",
            "--fence-helper", helper, "--confirm", "PROMOTE-FENCED",
        )
        self.run_ops("detect", *probe)
        self.run_ops(*promote, repo=self.repo, expected=1)
        self.assertFalse(trace.exists())

        self.server.health = (302, b"")
        self.run_ops("detect", *probe, expected=1)
        self.server.health = (503, b"down")
        self.run_ops("detect", *probe, expected=3)
        deny.touch()
        self.run_ops(*promote, repo=self.repo, expected=1)
        self.assertEqual(self.records(self.standby), [])
        self.assertFalse(list(self.root.glob(".hub-rollback-*.sqlite3")))
        deny.unlink()
        self.run_ops(*promote, repo=self.repo)
        self.assertEqual(self.records(self.standby), [("restored",)])
        calls = [json.loads(line) for line in trace.read_text().splitlines()]
        self.assertEqual([call["operation"] for call in calls], ["acquire", "verify"] * 2)
        self.assertEqual(calls[2]["attempt"], calls[3]["attempt"])
        self.assertNotEqual(calls[0]["attempt"], calls[2]["attempt"])


if __name__ == "__main__":
    unittest.main()
