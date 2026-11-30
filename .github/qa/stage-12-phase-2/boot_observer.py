"""Inspect runtime processes and logind from the test administrator's session."""
import json
from pathlib import Path
import pwd
import subprocess
import sys


def root(*args):
    return subprocess.run(args, capture_output=True, text=True).stdout.strip()


user = sys.argv[1]
uid = pwd.getpwnam(user).pw_uid
processes = []
for path in Path("/proc").iterdir():
    if not path.name.isdigit():
        continue
    try:
        if path.stat().st_uid == uid and (path / "exe").resolve(strict=True).name == "svode-remote-agent":
            processes.append(int(path.name))
    except (FileNotFoundError, PermissionError, ProcessLookupError):
        pass
print(json.dumps({
    "boot": Path("/proc/sys/kernel/random/boot_id").read_text().strip(),
    "runtimePids": sorted(processes),
    "sessions": root("loginctl", "show-user", user, "-p", "Sessions", "--value").split(),
    "manager": root("systemctl", "is-active", f"user@{uid}.service"),
    "linger": Path(f"/var/lib/systemd/linger/{user}").is_file(),
}))
