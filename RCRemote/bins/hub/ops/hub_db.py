#!/usr/bin/env python3
"""Linux operations for a Hub SQLite database. Uses only the standard library."""

import argparse
from contextlib import closing, contextmanager
from datetime import datetime, timedelta, timezone
import fcntl
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import ssl
import stat
import subprocess
import sys
import tempfile
import time
import uuid
from urllib.parse import urlsplit


SNAPSHOT = re.compile(r"hub-(\d{8}T\d{6}Z)-[0-9a-f]{12}")
DB_FILE = "hub.sqlite3"
MANIFEST = "manifest.json"
SIDECARS = ("-wal", "-shm", "-journal")
SQLITE_HEADER = b"SQLite format 3\x00"
CONFIRMATION = "RESTORE-OFFLINE"
PROMOTION = "PROMOTE-FENCED"
NODE_ID = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}")


class OperationError(Exception):
    pass


class Parser(argparse.ArgumentParser):
    def error(self, _message):
        self.print_usage(sys.stderr)
        self.exit(2, "Invalid arguments. See --help.\n")


def regular(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode):
        raise OperationError("Expected a regular file.")
    return info


def database_path(path, repository):
    database = path.parent.resolve(strict=True) / path.name
    if database.is_relative_to(repository):
        raise OperationError("The live database must be outside the snapshot repository.")
    return database


def require_sqlite_file(path):
    info = regular(path)
    if info.st_uid != os.geteuid():
        raise OperationError("Run as the Hub database owner.")
    with path.open("rb") as stream:
        if stream.read(len(SQLITE_HEADER)) != SQLITE_HEADER:
            raise OperationError("The selected file has no SQLite header.")


def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


@contextmanager
def exclusive_lock(path):
    fd = os.open(path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid():
            raise OperationError("Lock must be a regular file owned by the current user.")
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise OperationError("Database or snapshot repository is locked.") from None
        yield
    finally:
        os.close(fd)


def open_repository(path, create):
    if create:
        path.mkdir(mode=0o700, exist_ok=True)
    info = path.lstat()
    if (
        not stat.S_ISDIR(info.st_mode)
        or info.st_uid != os.geteuid()
        or info.st_mode & 0o077
    ):
        raise OperationError("Snapshot repository must be a private directory owned by the current user.")
    repository = path.resolve(strict=True)
    if create:
        sync_directory(repository.parent)
    return repository


def sqlite_source(path, immutable=False):
    options = "mode=ro&immutable=1" if immutable else "mode=ro"
    return sqlite3.connect(f"{path.as_uri()}?{options}", uri=True, timeout=2)


def require_hub_schema(db):
    tables = db.execute(
        "SELECT name FROM sqlite_schema WHERE type = 'table'"
        " AND name IN ('devices', 'audit', 'relay_revocations')"
    )
    if {name for (name,) in tables} != {"devices", "audit", "relay_revocations"}:
        raise OperationError("Database does not contain the expected Hub schema.")


def check_integrity(path):
    with closing(sqlite_source(path, immutable=True)) as db:
        require_hub_schema(db)
        result = db.execute("PRAGMA integrity_check")
        if result.fetchone() != ("ok",) or result.fetchone() is not None:
            raise OperationError("SQLite integrity check failed.")


def fingerprint(path):
    info = regular(path)
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        while chunk := stream.read(1024 * 1024):
            digest.update(chunk)
    return {"format": 1, "size_bytes": info.st_size, "sha256": digest.hexdigest()}


def check_bundle(bundle):
    info = bundle.lstat()
    if not stat.S_ISDIR(info.st_mode) or {p.name for p in bundle.iterdir()} != {DB_FILE, MANIFEST}:
        raise OperationError("Unexpected snapshot layout.")
    manifest = bundle / MANIFEST
    if regular(manifest).st_size > 4096:
        raise OperationError("Invalid snapshot manifest.")
    metadata = json.loads(manifest.read_text(encoding="utf-8"))
    image = bundle / DB_FILE
    if metadata != fingerprint(image):
        raise OperationError("Snapshot checksum or size verification failed.")
    check_integrity(image)
    return image, metadata


def backup(database, repository, timeout):
    require_sqlite_file(database)
    created_at = datetime.now(timezone.utc)
    started = time.monotonic()

    def progress(_status, _remaining, _total):
        if time.monotonic() - started > timeout:
            raise OperationError("SQLite online backup exceeded its time limit.")

    with tempfile.TemporaryDirectory(prefix=".partial-", dir=repository) as temporary:
        bundle = Path(temporary) / "bundle"
        bundle.mkdir(mode=0o700)
        image = bundle / DB_FILE
        with closing(sqlite_source(database)) as source, closing(sqlite3.connect(image)) as target:
            require_hub_schema(source)
            source.backup(target, pages=256, progress=progress, sleep=0.05)
            if target.execute("PRAGMA journal_mode=DELETE").fetchone() != ("delete",):
                raise OperationError("Snapshot could not be sealed as a standalone database.")
        check_integrity(image)
        with image.open("rb") as stream:
            os.fsync(stream.fileno())
        with (bundle / MANIFEST).open("x", encoding="utf-8") as stream:
            json.dump(fingerprint(image), stream, sort_keys=True)
            stream.write("\n")
            stream.flush()
            os.fsync(stream.fileno())
        if {p.name for p in bundle.iterdir()} != {DB_FILE, MANIFEST}:
            raise OperationError("Snapshot contains SQLite sidecar files.")
        sync_directory(bundle)
        name = f"hub-{created_at:%Y%m%dT%H%M%SZ}-{uuid.uuid4().hex[:12]}"
        bundle.rename(repository / name)
        sync_directory(repository)
    print(f"Snapshot created: {name}")


def snapshot_path(repository, name):
    if not SNAPSHOT.fullmatch(name):
        raise OperationError("Invalid snapshot ID.")
    return repository / name


def snapshot_time(name):
    match = SNAPSHOT.fullmatch(name)
    if not match:
        raise OperationError("Invalid snapshot ID.")
    return datetime.strptime(match[1], "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)


def prune(repository, keep_days):
    cutoff = datetime.now(timezone.utc) - timedelta(days=keep_days)
    kept_verified = False
    removed = 0
    skipped = 0
    for bundle in sorted(repository.iterdir(), reverse=True):
        match = SNAPSHOT.fullmatch(bundle.name)
        if not match:
            continue
        try:
            created = snapshot_time(bundle.name)
            check_bundle(bundle)
        except (OperationError, OSError, ValueError, sqlite3.Error):
            skipped += 1
            continue
        if kept_verified and created < cutoff:
            retired = repository / f".prune-{uuid.uuid4().hex}"
            bundle.rename(retired)
            sync_directory(repository)
            (retired / DB_FILE).unlink()
            (retired / MANIFEST).unlink()
            retired.rmdir()
            sync_directory(repository)
            removed += 1
        kept_verified = True
    print(f"Expired snapshots removed: {removed}. Unverified snapshots skipped: {skipped}.")


def require_no_sidecars(database):
    for suffix in SIDECARS:
        if os.path.lexists(str(database) + suffix):
            raise OperationError("SQLite sidecars exist. Stop writers cleanly before restoring.")


def copy_private(source, target):
    with source.open("rb") as reader, target.open("xb") as writer:
        shutil.copyfileobj(reader, writer, length=1024 * 1024)
        writer.flush()
        os.fsync(writer.fileno())


def import_snapshot(repository, incoming):
    destination = snapshot_path(repository, incoming.name)
    image, metadata = check_bundle(incoming)
    if os.path.lexists(destination):
        if check_bundle(destination)[1] != metadata:
            raise OperationError("Snapshot ID already exists with different contents.")
    else:
        with tempfile.TemporaryDirectory(prefix=".import-", dir=repository) as temporary:
            stage = Path(temporary) / "bundle"
            stage.mkdir(mode=0o700)
            copy_private(image, stage / DB_FILE)
            copy_private(incoming / MANIFEST, stage / MANIFEST)
            if check_bundle(stage)[1] != metadata:
                raise OperationError("Imported snapshot changed during transfer.")
            sync_directory(stage)
            stage.rename(destination)
            sync_directory(repository)
    print(f"Snapshot available: {destination.name}")


def latest_snapshot(repository, max_age):
    if not 1 <= max_age <= 86400 * 30:
        raise OperationError("Maximum snapshot age must be between 1 second and 30 days.")
    bundle = max(
        (entry for entry in repository.iterdir() if SNAPSHOT.fullmatch(entry.name)),
        default=None,
    )
    if bundle is None:
        raise OperationError("No published snapshot is available.")
    check_age(bundle, max_age)
    return bundle


def check_age(bundle, max_age):
    age = (datetime.now(timezone.utc) - snapshot_time(bundle.name)).total_seconds()
    if age < 0 or age > max_age:
        raise OperationError("Latest snapshot is stale or dated in the future.")
    return int(age)


def check_restore_target(database, image_size):
    require_no_sidecars(database)
    current_size = 0
    if os.path.lexists(database):
        require_sqlite_file(database)
        with closing(sqlite_source(database, immutable=True)) as current:
            require_hub_schema(current)
        current_size = regular(database).st_size
    if shutil.disk_usage(database.parent).free < image_size + current_size:
        raise OperationError("Insufficient free space for staging and rollback.")


def standby_ready(database, bundle, max_age):
    _, metadata = check_bundle(bundle)
    with exclusive_lock(Path(str(database) + ".lock")):
        check_restore_target(database, metadata["size_bytes"])
        # Confirm the target directory allows the same staging operation as restore.
        with tempfile.TemporaryDirectory(prefix=".hub-readiness-", dir=database.parent):
            pass
        return check_age(bundle, max_age)


def primary_failed(args):
    url = urlsplit(args.primary_health)
    loopback = url.hostname in {"127.0.0.1", "::1"}
    if (
        not url.hostname
        or url.scheme not in {"http", "https"}
        or (url.scheme == "http" and not loopback)
        or url.username is not None
        or url.password is not None
        or url.path != "/api/v1/health"
        or url.query
        or url.fragment
    ):
        raise OperationError("Use an HTTPS Hub health URL or a loopback HTTP health URL.")
    if not (3 <= args.samples <= 10 and 1 <= args.interval <= 60 and 1 <= args.probe_timeout <= 30):
        raise OperationError("Probe requires 3–10 samples, a 1–60 s interval and a 1–30 s timeout.")

    connection_type = http.client.HTTPSConnection if url.scheme == "https" else http.client.HTTPConnection
    for sample in range(args.samples):
        with closing(connection_type(url.hostname, url.port, timeout=args.probe_timeout)) as conn:
            try:
                conn.request("GET", url.path, headers={"Connection": "close"})
                response = conn.getresponse()
                if response.status == 200 and response.read(16).strip() == b"ok":
                    return False
                if not 500 <= response.status <= 599:
                    raise OperationError("Primary health endpoint returned an unexpected response.")
            except ssl.SSLError:
                raise OperationError("Primary health TLS verification or handshake failed.") from None
            except (OSError, http.client.HTTPException):
                pass
        if sample + 1 < args.samples:
            time.sleep(args.interval)
    return True


def verify_fence(args):
    if (
        not all(NODE_ID.fullmatch(value) for value in (args.cluster, args.primary, args.standby))
        or args.primary == args.standby
    ):
        raise OperationError("Cluster and distinct node IDs are required.")
    helper = args.fence_helper
    if not helper.is_absolute():
        raise OperationError("Fence helper must be an absolute executable path.")
    info = regular(helper)
    if info.st_uid not in {0, os.geteuid()} or info.st_mode & 0o022 or not os.access(helper, os.X_OK):
        raise OperationError("Fence helper must be executable and writable only by its trusted owner.")
    proof = {
        "cluster": args.cluster,
        "primary": args.primary,
        "standby": args.standby,
        "attempt": uuid.uuid4().hex,
    }
    for operation in ("acquire", "verify"):
        try:
            response = subprocess.run(
                [str(helper)],
                input=json.dumps({**proof, "operation": operation}).encode("utf-8"),
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                timeout=30,
                check=True,
            )
            accepted = json.loads(response.stdout) == {**proof, "operation": operation, "status": "fenced"}
        except (OSError, ValueError, subprocess.SubprocessError):
            accepted = False
        if not accepted:
            raise OperationError("Authoritative fencing could not be confirmed. Keep the standby stopped.")


def restore(database, bundle, authorize=None):
    image, metadata = check_bundle(bundle)
    with exclusive_lock(Path(str(database) + ".lock")):
        check_restore_target(database, metadata["size_bytes"])
        rollback = None
        with tempfile.TemporaryDirectory(prefix=".hub-restore-", dir=database.parent) as temporary:
            stage = Path(temporary) / DB_FILE
            copy_private(image, stage)
            if fingerprint(stage) != metadata:
                raise OperationError("Staged restore does not match the verified snapshot.")
            if os.path.lexists(database):
                old = Path(temporary) / "previous.sqlite3"
                copy_private(database, old)
                rollback = database.parent / f".hub-rollback-{uuid.uuid4().hex}.sqlite3"
            require_no_sidecars(database)
            if authorize is not None:
                authorize()
            require_no_sidecars(database)
            if rollback is not None:
                old.rename(rollback)
                sync_directory(database.parent)
            os.replace(stage, database)
            sync_directory(database.parent)
        if rollback is not None:
            print(f"Previous database saved as: {rollback.name}")
    print("Database restored. Hub remains stopped.")


def probe_options(parser):
    parser.add_argument("--primary-health", required=True)
    parser.add_argument("--samples", type=int, default=3)
    parser.add_argument("--interval", type=int, default=2)
    parser.add_argument("--probe-timeout", type=int, default=3)


def standby_options(parser):
    parser.add_argument("--database", required=True, type=Path)
    parser.add_argument("--max-age", type=int, default=900, help="maximum snapshot age in seconds")


def parse_args():
    parser = Parser(description=__doc__)
    parser.add_argument("--repository", type=Path, help="required for all actions except detect")
    actions = parser.add_subparsers(dest="action", required=True)
    for name, help_text in (
        ("backup", "create and verify a live snapshot"),
        ("cycle", "backup and then apply retention for a scheduled job"),
    ):
        snapshot = actions.add_parser(name, help=help_text)
        snapshot.add_argument("--database", required=True, type=Path)
        snapshot.add_argument("--timeout", type=int, default=300, help="SQLite backup time limit in seconds")
        if name == "cycle":
            snapshot.add_argument("--keep-days", type=int, default=14)
    verify = actions.add_parser("verify", help="check snapshot layout, SHA-256 and SQLite integrity")
    verify.add_argument("snapshot")
    retention = actions.add_parser("prune", help="remove expired verified snapshots")
    retention.add_argument("--keep-days", type=int, default=14)
    recover = actions.add_parser("restore", help="restore a verified snapshot to an offline Hub")
    recover.add_argument("snapshot")
    recover.add_argument("--database", required=True, type=Path)
    recover.add_argument("--confirm", required=True, choices=[CONFIRMATION])
    incoming = actions.add_parser("import", help="verify and atomically publish a copied snapshot")
    incoming.add_argument("bundle", type=Path)
    standby_options(actions.add_parser("ready", help="verify the latest snapshot and offline target"))
    probe_options(actions.add_parser("detect", help="probe the primary without making changes"))
    promote = actions.add_parser("promote", help="detect failure, fence the primary and restore the standby")
    standby_options(promote)
    probe_options(promote)
    promote.add_argument("--cluster", required=True)
    promote.add_argument("--primary", required=True)
    promote.add_argument("--standby", required=True)
    promote.add_argument("--fence-helper", required=True, type=Path)
    promote.add_argument("--confirm", required=True, choices=[PROMOTION])
    return parser.parse_args()


def main():
    os.umask(0o077)
    args = parse_args()
    action = args.action
    try:
        if action == "detect":
            failed = primary_failed(args)
            print("Primary suspected unavailable." if failed else "Primary responded.")
            return 3 if failed else 0
        if args.repository is None:
            raise OperationError("--repository is required.")
        repository = open_repository(args.repository, create=action in {"backup", "cycle", "import"})
        with exclusive_lock(repository / ".ops.lock"):
            if action in {"backup", "cycle"}:
                if not 1 <= args.timeout <= 86400:
                    raise OperationError("Backup timeout must be between 1 and 86400 seconds.")
                if action == "cycle" and not 1 <= args.keep_days <= 36500:
                    raise OperationError("Retention must be between 1 and 36500 days.")
                backup(database_path(args.database, repository), repository, args.timeout)
                if action == "cycle":
                    prune(repository, args.keep_days)
            elif action == "verify":
                check_bundle(snapshot_path(repository, args.snapshot))
                print(f"Snapshot verified: {args.snapshot}")
            elif action == "prune":
                if not 1 <= args.keep_days <= 36500:
                    raise OperationError("Retention must be between 1 and 36500 days.")
                prune(repository, args.keep_days)
            elif action == "import":
                import_snapshot(repository, args.bundle.absolute())
            elif action == "restore":
                restore(database_path(args.database, repository), snapshot_path(repository, args.snapshot))
            elif action in {"ready", "promote"}:
                database = database_path(args.database, repository)
                bundle = latest_snapshot(repository, args.max_age)
                if action == "ready":
                    age = standby_ready(database, bundle, args.max_age)
                    print(f"Standby storage ready: {bundle.name}, age {age} s. Primary not fenced.")
                else:
                    if not primary_failed(args):
                        raise OperationError("Primary is reachable. Promotion refused.")

                    def authorize():
                        check_age(bundle, args.max_age)
                        verify_fence(args)
                        check_age(bundle, args.max_age)

                    restore(database, bundle, authorize=authorize)
                    print("Authoritative fence confirmed. Keep it in place during standby startup.")
    except OperationError as error:
        print(f"{action} refused or failed. {error}", file=sys.stderr)
        return 1
    except (OSError, ValueError, sqlite3.Error):
        print(f"{action} failed. Check file ownership, permissions, disk space and database state.", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print(f"{action} interrupted. Inspect the repository and destination before retrying.", file=sys.stderr)
        return 130
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
