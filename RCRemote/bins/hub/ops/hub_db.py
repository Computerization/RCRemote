#!/usr/bin/env python3
"""Linux operations for a Hub SQLite database. Uses only the standard library."""

import argparse
from contextlib import closing, contextmanager
from datetime import datetime, timedelta, timezone
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import sqlite3
import stat
import sys
import tempfile
import time
import uuid


SNAPSHOT = re.compile(r"hub-(\d{8}T\d{6}Z)-[0-9a-f]{12}")
DB_FILE = "hub.sqlite3"
MANIFEST = "manifest.json"
SIDECARS = ("-wal", "-shm", "-journal")
SQLITE_HEADER = b"SQLite format 3\x00"
CONFIRMATION = "RESTORE-OFFLINE"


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
        name = f"hub-{datetime.now(timezone.utc):%Y%m%dT%H%M%SZ}-{uuid.uuid4().hex[:12]}"
        bundle.rename(repository / name)
        sync_directory(repository)
    print(f"Snapshot created: {name}")


def snapshot_path(repository, name):
    if not SNAPSHOT.fullmatch(name):
        raise OperationError("Invalid snapshot ID.")
    return repository / name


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
            created = datetime.strptime(match[1], "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)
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


def restore(database, bundle, confirmation):
    if confirmation != CONFIRMATION:
        raise OperationError("Restore requires --confirm RESTORE-OFFLINE.")
    image, metadata = check_bundle(bundle)
    with exclusive_lock(Path(str(database) + ".lock")):
        require_no_sidecars(database)
        rollback = None
        with tempfile.TemporaryDirectory(prefix=".hub-restore-", dir=database.parent) as temporary:
            stage = Path(temporary) / DB_FILE
            copy_private(image, stage)
            if fingerprint(stage) != metadata:
                raise OperationError("Staged restore does not match the verified snapshot.")
            if os.path.lexists(database):
                require_sqlite_file(database)
                with closing(sqlite_source(database, immutable=True)) as current:
                    require_hub_schema(current)
                old = Path(temporary) / "previous.sqlite3"
                copy_private(database, old)
                rollback = database.parent / f".hub-rollback-{uuid.uuid4().hex}.sqlite3"
                old.rename(rollback)
                sync_directory(database.parent)
            require_no_sidecars(database)
            os.replace(stage, database)
            sync_directory(database.parent)
        if rollback is not None:
            print(f"Previous database saved as: {rollback.name}")
    print("Database restored. Hub remains stopped.")


def parse_args():
    parser = Parser(description=__doc__)
    parser.add_argument("--repository", required=True, type=Path)
    actions = parser.add_subparsers(dest="action", required=True)
    snapshot = actions.add_parser("backup", help="create and verify a live snapshot")
    snapshot.add_argument("--database", required=True, type=Path)
    snapshot.add_argument("--timeout", type=int, default=300, help="SQLite backup time limit in seconds")
    verify = actions.add_parser("verify", help="check snapshot layout, SHA-256 and SQLite integrity")
    verify.add_argument("snapshot")
    retention = actions.add_parser("prune", help="remove expired verified snapshots")
    retention.add_argument("--keep-days", type=int, default=14)
    recover = actions.add_parser("restore", help="restore a verified snapshot to an offline Hub")
    recover.add_argument("snapshot")
    recover.add_argument("--database", required=True, type=Path)
    recover.add_argument("--confirm", required=True, choices=[CONFIRMATION])
    return parser.parse_args()


def main():
    os.umask(0o077)
    args = parse_args()
    action = args.action
    try:
        repository = open_repository(args.repository, create=action == "backup")
        with exclusive_lock(repository / ".ops.lock"):
            if action == "backup":
                if not 1 <= args.timeout <= 86400:
                    raise OperationError("Backup timeout must be between 1 and 86400 seconds.")
                backup(database_path(args.database, repository), repository, args.timeout)
            elif action == "verify":
                check_bundle(snapshot_path(repository, args.snapshot))
                print(f"Snapshot verified: {args.snapshot}")
            elif action == "prune":
                if not 1 <= args.keep_days <= 36500:
                    raise OperationError("Retention must be between 1 and 36500 days.")
                prune(repository, args.keep_days)
            else:
                restore(
                    database_path(args.database, repository),
                    snapshot_path(repository, args.snapshot),
                    args.confirm,
                )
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
