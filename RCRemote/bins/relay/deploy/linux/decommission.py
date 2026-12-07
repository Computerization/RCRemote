#!/usr/bin/python3 -I
"""Clean up a locally provisioned, dedicated RCRemote relay installation."""

import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def hex_token(value):
    return isinstance(value, str) and re.fullmatch(r"[0-9a-f]{32}", value) is not None


class Removal:
    def __init__(self, script):
        self.helper_dir = script.parent
        self.node = script.parent.name
        if not re.fullmatch(r"[A-Za-z0-9-]{1,32}", self.node):
            raise ValueError("Invalid relay node ID")
        if self.helper_dir != Path("/usr/local/libexec/rcrrelay") / self.node:
            raise ValueError("Install the removal helper in the dedicated relay directory")
        self.service = f"rcrrelay-{self.node}.service"
        self.watch = f"rcrrelay-remove-{self.node}.path"
        self.worker = f"rcrrelay-remove-{self.node}.service"
        self.marker = Path(f"/run/rcrrelay-{self.node}/removal-job")
        self.config = Path("/etc/rcrrelay-nodes") / self.node
        self.data = Path("/var/lib/rcrrelay-nodes") / self.node
        self.logs = Path("/var/log/rcrrelay-nodes") / self.node
        self.dynamic_data = Path(f"/var/lib/rcrrelay-{self.node}")
        self.private_data = Path(f"/var/lib/private/rcrrelay-{self.node}")
        self.dynamic_logs = Path(f"/var/log/rcrrelay-{self.node}")
        self.private_logs = Path(f"/var/log/private/rcrrelay-{self.node}")
        self.receipt = self.helper_dir / "pending.json"
        self.http = build_opener(ProxyHandler({}), NoRedirect())

    def signal(self, job):
        if not hex_token(job):
            raise ValueError("Invalid removal job")
        with tempfile.NamedTemporaryFile(
            mode="w", dir=str(self.marker.parent), prefix=".removal-", delete=False
        ) as temporary:
            temporary.write(job + "\n")
            path = Path(temporary.name)
        try:
            os.replace(str(path), str(self.marker))
        finally:
            if path.exists():
                path.unlink()

    def control(self, receipt, action):
        hub = urlsplit(receipt["hub"])
        loopback = hub.hostname in ("127.0.0.1", "::1")
        if (
            (hub.scheme != "https" and not (hub.scheme == "http" and loopback))
            or not hub.hostname
            or hub.username is not None
            or hub.path not in ("", "/")
            or hub.query
            or hub.fragment
            or not re.fullmatch(r"[0-9A-Fa-f]{32}", receipt["key"])
            or not hex_token(receipt["job"])
        ):
            raise ValueError("Invalid local relay removal configuration")
        url = f"{hub.scheme}://{hub.netloc}/api/v1/relay/removal/{self.node}"
        request = Request(
            url,
            data=json.dumps({"action": action, "job": receipt["job"]}).encode(),
            headers={
                "Authorization": "Bearer " + receipt["key"],
                "Content-Type": "application/json",
            },
        )
        with self.http.open(request, timeout=8) as response:
            if action == "claim":
                reply = json.loads(response.read(4096))
                if reply.get("job") != receipt["job"]:
                    raise RuntimeError("Hub did not authorize this removal job")

    def claim(self):
        if self.receipt.exists():
            return json.loads(self.receipt.read_text())
        flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
        with os.fdopen(os.open(str(self.marker), flags), "rb") as marker:
            if not stat.S_ISREG(os.fstat(marker.fileno()).st_mode):
                raise ValueError("Invalid relay removal trigger")
            job = marker.read(64).decode().strip()
        hub = json.loads((self.config / "removal.json").read_text())["hub"]
        key = (self.config / "managed.key").read_text().strip()
        receipt = {"hub": hub, "key": key, "job": job}
        self.control(receipt, "claim")
        with tempfile.NamedTemporaryFile(
            mode="w", dir=str(self.helper_dir), prefix=".receipt-", delete=False
        ) as output:
            json.dump(receipt, output)
            output.flush()
            os.fsync(output.fileno())
            path = output.name
        os.replace(path, str(self.receipt))
        directory = os.open(str(self.helper_dir), os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
        return receipt

    def run(self):
        if os.geteuid() != 0 or not shutil.rmtree.avoids_symlink_attacks:
            raise RuntimeError("The relay removal worker requires root and safe directory removal")
        for parent in (
            self.helper_dir.parent, self.helper_dir, self.config.parent, self.config,
            self.data.parent, self.logs.parent, self.private_data.parent, self.private_logs.parent,
        ):
            require_root_directory(parent)
        receipt = self.claim()
        units = Path("/etc/systemd/system")
        disable_unit(units, self.service)
        for path in (
            self.config, self.data, self.logs, self.dynamic_data, self.private_data,
            self.dynamic_logs, self.private_logs, self.marker.parent,
        ):
            remove(path)
        # The watcher can resume this receipt even after a restart of the host.
        self.control(receipt, "completed")
        disable_unit(units, self.watch)
        remove(units / self.worker)
        remove(units / (self.worker + ".d"))
        subprocess.run(["systemctl", "daemon-reload"], check=True)
        remove(self.helper_dir)


def require_root_directory(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise RuntimeError("Unsafe relay installation directory")


def disable_unit(units, unit):
    if (units / unit).exists():
        subprocess.run(["systemctl", "disable", "--now", unit], check=True)
    remove(units / unit)
    remove(units / (unit + ".d"))


def remove(path):
    try:
        info = path.lstat()
    except FileNotFoundError:
        return
    if stat.S_ISDIR(info.st_mode):
        shutil.rmtree(str(path))
    else:
        path.unlink()


if __name__ == "__main__":
    os.umask(0o077)
    if len(sys.argv) != 2:
        sys.exit("Supply a relay removal job ID or --worker")
    removal = Removal(Path(__file__).absolute())
    if sys.argv[1] == "--worker":
        removal.run()
    else:
        removal.signal(sys.argv[1])
